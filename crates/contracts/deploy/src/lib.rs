//! `ever-one-deploy-api` — where a project's site runs (rules R75–R77, R107).
//!
//! A [`DeployTarget`] ships a project's immutable render and serves it; `hosting` (Ever-hosted on
//! Kubernetes, `one-<project>.ever.app`), `hosting-local` (self-host and development) and
//! `deploy-fake` (tests) implement it and register into [`DeployTargets`]. Targets report progress
//! through the [`DeploymentReports`] slot the `deployments` plugin fills, which applies the
//! lifecycle rules (terminal is sticky, a URL is learned once, the platform never invents a
//! status or a URL). Promote and rollback are [`DeployTarget::repoint`]: an alias moved to an
//! existing render, never a rebuild (R76).
//!
//! Two more slots keep later plugins independent: [`Runtimes`] (where a project's framework UI
//! answers, for `surfaces`) and [`DeployGates`] (the billing check).
//!
//! [`workload`] is the target-neutral workload spec every resource kind compiles to (spec 022 /
//! H01 decisions 12–14), with its canonical JSON and hash; `DeployTarget` is unchanged by it.
//!
//! [`workload_target`] is the seam those workloads reach a target through (spec 024 / H03): the
//! [`workload_target::WorkloadTarget`] trait every compute adapter implements, its plan and
//! observation types, the closed capability set, the adapter registry and the target directory
//! slot. It sits next to `DeployTarget`, which it does not change either.
//!
//! [`pipeline`] holds the slots of spec 031 / H10's deployment pipeline: [`pipeline::DeployRequests`]
//! (the one way to deploy a resource), [`pipeline::DeployApprovals`] and [`pipeline::Builds`].
//!
//! [`approvals`] holds spec 044 / H23's [`approvals::ActionApprovals`]: approvals for what is not
//! a deployment (rollout waves, bulk deletes, restores, environment and resource deletes).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

pub mod approvals;
pub mod job_reports;
pub mod mount_paths;
pub mod pipeline;
pub mod runtime_options;
pub mod volume_target;
pub mod workload;
pub mod workload_target;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_project_registry_api::ProjectRef;
use serde::{Deserialize, Serialize};

/// The three built-in environments (custom ones come from `ever.yml environments:`).
pub const ENVIRONMENTS: [&str; 3] = ["production", "preview", "development"];

/// A deployment's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeployStatus {
    /// Accepted, not started.
    Queued,
    /// Building the render.
    Building,
    /// Serving (terminal).
    Ready,
    /// Failed (terminal).
    Error,
    /// Stopped (terminal).
    Canceled,
    /// The target cannot tell.
    Unknown,
}

impl DeployStatus {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Building => "building",
            Self::Ready => "ready",
            Self::Error => "error",
            Self::Canceled => "canceled",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "building" => Some(Self::Building),
            "ready" => Some(Self::Ready),
            "error" => Some(Self::Error),
            "canceled" | "cancelled" => Some(Self::Canceled),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// `ready`, `error` and `canceled` never change again.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Ready | Self::Error | Self::Canceled)
    }
}

/// Why a deployment has no URL yet.
pub const PENDING_REASONS: [&str; 4] = [
    "publish-not-run",
    "publish-failed",
    "upload-not-run",
    "upload-failed",
];

/// What to ship.
#[derive(Debug, Clone)]
pub struct DeployRequest {
    /// The deployment row's id (`dpl_<uuid>`), for progress reports.
    pub deployment_id: String,
    /// The project.
    pub project: ProjectRef,
    /// The environment.
    pub environment: String,
    /// What to build: a branch, a tag or a sha (the project's branch when absent).
    pub git_ref: Option<String>,
    /// The preview ref this deployment serves at `<project>-<ref>.<zone>` (spec 001 D17, R151): set
    /// only for a `preview` deploy that names a ref. `None` serves the environment itself.
    pub preview: Option<PreviewRef>,
    /// Who asked (builds run as the person, R56).
    pub actor: Option<AccountId>,
    /// The actor asked for this deploy themselves. `false` for a platform deploy (a re-bake from
    /// the data-repo watch), whose `actor` is the project's creator for the clone and the
    /// attribution only: targets pass it on to `TaskSpec::started_by_actor`, so such a build's
    /// program gets no identity (spec 009).
    pub started_by_actor: bool,
    /// Asked for from a team's single sign-on session ([`TaskSpec::scoped`] for its build).
    pub scoped: bool,
}

/// What a target knows right after accepting a deploy.
#[derive(Debug, Clone, Default)]
pub struct Accepted {
    /// The target's own reference for the job.
    pub job: Option<String>,
}

/// A progress report from a target (every field optional; the rules decide what sticks).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeployUpdate {
    /// New status.
    pub status: Option<DeployStatus>,
    /// The commit that was built.
    pub commit: Option<String>,
    /// The immutable render.
    pub render_id: Option<String>,
    /// The URL, once known.
    pub url: Option<String>,
    /// Why there is no URL yet (one of [`PENDING_REASONS`]).
    pub pending_reason: Option<String>,
}

/// A place a site runs.
#[async_trait]
pub trait DeployTarget: Send + Sync {
    /// Stable id: `ever` (hosted), `local`, `fake`, or a framework target name.
    fn id(&self) -> &str;

    /// Whether promote and rollback can re-point without a rebuild here.
    fn can_repoint(&self) -> bool;

    /// Starts shipping; progress arrives later through [`DeploymentReports`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when the target is not set up; host failures.
    async fn deploy(&self, request: &DeployRequest) -> Result<Accepted, OneError>;

    /// Points `alias` of `project` (an environment, or one preview ref of it) at an existing
    /// render; returns the URL it now serves.
    ///
    /// # Errors
    /// [`OneError::Invalid`] (`unsupported`) when the target cannot re-point; host failures.
    async fn repoint(
        &self,
        project: &ProjectRef,
        alias: &SiteAlias,
        render_id: &str,
    ) -> Result<Option<String>, OneError>;

    /// Stops a deployment that has not finished (best effort). `job` is what
    /// [`DeployTarget::deploy`] returned in [`Accepted::job`].
    ///
    /// # Errors
    /// Host failures.
    async fn cancel(&self, deployment_id: &str, job: Option<&str>) -> Result<(), OneError> {
        let _ = (deployment_id, job);
        Ok(())
    }
}

/// The registry of targets.
#[derive(Clone, Default)]
pub struct DeployTargets {
    inner: Arc<RwLock<Vec<Arc<dyn DeployTarget>>>>,
}

impl std::fmt::Debug for DeployTargets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployTargets")
            .field("ids", &self.ids())
            .finish()
    }
}

impl DeployTargets {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a target (replacing one with the same id).
    pub fn register(&self, target: Arc<dyn DeployTarget>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|t| t.id() != target.id());
        list.push(target);
    }

    /// A target by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn DeployTarget>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|t| t.id() == id)
            .cloned()
    }

    /// The first of `wanted` that is configured, else the last registered (a hosted target
    /// registers after the local one).
    #[must_use]
    pub fn select(&self, wanted: &[Option<&str>]) -> Option<Arc<dyn DeployTarget>> {
        wanted
            .iter()
            .flatten()
            .find_map(|id| self.get(id))
            .or_else(|| {
                self.inner
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .last()
                    .cloned()
            })
    }

    /// Every configured target id.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|t| t.id().to_owned())
            .collect()
    }
}

/// Applies a target's progress report to a deployment.
#[async_trait]
pub trait DeploymentReporter: Send + Sync {
    /// Records `update` for `deployment_id` under the lifecycle rules.
    ///
    /// # Errors
    /// Storage failures; an unknown deployment.
    async fn report(&self, deployment_id: &str, update: DeployUpdate) -> Result<(), OneError>;
}

/// The slot the `deployments` plugin fills.
#[derive(Clone, Default)]
pub struct DeploymentReports {
    inner: ever_one_core::BoundSlot<dyn DeploymentReporter>,
}

ever_one_core::single_provider_slot!(DeploymentReports, inner, dyn DeploymentReporter);

impl std::fmt::Debug for DeploymentReports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeploymentReports").finish_non_exhaustive()
    }
}

impl DeploymentReports {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the reporter.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        reporter: Arc<dyn DeploymentReporter>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(reporter)
    }

    /// Reports progress (dropped when no `deployments` plugin is installed).
    ///
    /// # Errors
    /// The reporter's.
    pub async fn report(&self, deployment_id: &str, update: DeployUpdate) -> Result<(), OneError> {
        let reporter = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match reporter {
            Some(r) => r.report(deployment_id, update).await,
            None => Ok(()),
        }
    }
}

/// Where a project's framework runtime answers, for reading its UI views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEndpoint {
    /// Base URL (`https://one-<project>.ever.app`, or an internal service URL).
    pub base_url: String,
    /// The framework UI's session token (never sent to a browser, R73).
    pub ui_token: String,
    /// The token `/__ever/revalidate` accepts (`x-ever-revalidate-token`).
    pub revalidate_token: Option<String>,
}

/// Knows where runtimes answer.
#[async_trait]
pub trait RuntimeDirectory: Send + Sync {
    /// The runtime serving `environment` of `project`, if one is running.
    ///
    /// # Errors
    /// Storage failures.
    async fn endpoint(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<Option<RuntimeEndpoint>, OneError>;
}

/// The slot hosting fills.
#[derive(Clone, Default)]
pub struct Runtimes {
    inner: Arc<RwLock<Vec<Arc<dyn RuntimeDirectory>>>>,
}

impl std::fmt::Debug for Runtimes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtimes").finish_non_exhaustive()
    }
}

impl Runtimes {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a directory (several hosting plugins may run side by side).
    pub fn install(&self, directory: Arc<dyn RuntimeDirectory>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(directory);
    }

    /// The first directory that knows the runtime.
    ///
    /// # Errors
    /// A directory's.
    pub async fn endpoint(
        &self,
        project: &ProjectRef,
        environment: &str,
    ) -> Result<Option<RuntimeEndpoint>, OneError> {
        let list = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for d in list {
            if let Some(e) = d.endpoint(project, environment).await? {
                return Ok(Some(e));
            }
        }
        Ok(None)
    }
}

/// Starts deployments on behalf of the platform (a re-bake from the data-repo watch): the
/// `deployments` plugin fills it, so the row, the pointer and the live list stay in one place.
#[async_trait]
pub trait Deployer: Send + Sync {
    /// Deploys `environment` of `project` at `git_ref`; returns the deployment id.
    ///
    /// # Errors
    /// The gate's refusal, a missing target, the target's.
    async fn deploy(
        &self,
        project: &ProjectRef,
        environment: &str,
        git_ref: Option<&str>,
        source: &str,
    ) -> Result<String, OneError>;
}

/// The slot `deployments` fills.
#[derive(Clone, Default)]
pub struct Deployers {
    inner: ever_one_core::BoundSlot<dyn Deployer>,
}

ever_one_core::single_provider_slot!(Deployers, inner, dyn Deployer);

impl std::fmt::Debug for Deployers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deployers").finish_non_exhaustive()
    }
}

impl Deployers {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the deployer.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, deployer: Arc<dyn Deployer>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(deployer)
    }

    /// Deploys through the installed deployer.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a `deployments` plugin; the deployer's.
    pub async fn deploy(
        &self,
        project: &ProjectRef,
        environment: &str,
        git_ref: Option<&str>,
        source: &str,
    ) -> Result<String, OneError> {
        let d = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no deployments plugin is installed".into()))?;
        d.deploy(project, environment, git_ref, source).await
    }
}

/// What a deploy-time action is, for the billing gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatedAction {
    /// A new deployment.
    Deploy,
    /// A promote or rollback.
    Repoint,
}

/// The billing check (the `billing` plugin fills it; without it everything is allowed).
#[async_trait]
pub trait DeployGate: Send + Sync {
    /// `Ok` to proceed; [`OneError::Forbidden`] with the reason (spend cap, paused) otherwise.
    ///
    /// # Errors
    /// The refusal.
    async fn check(&self, workspace: WorkspaceId, action: GatedAction) -> Result<(), OneError>;
}

/// The slot `billing` fills.
#[derive(Clone, Default)]
pub struct DeployGates {
    inner: ever_one_core::BoundSlot<dyn DeployGate>,
}

ever_one_core::single_provider_slot!(DeployGates, inner, dyn DeployGate);

impl std::fmt::Debug for DeployGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployGates").finish_non_exhaustive()
    }
}

impl DeployGates {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the gate.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, gate: Arc<dyn DeployGate>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(gate)
    }

    /// Checks the gate (open when none is installed).
    ///
    /// # Errors
    /// The gate's refusal.
    pub async fn check(&self, workspace: WorkspaceId, action: GatedAction) -> Result<(), OneError> {
        let gate = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gate {
            Some(g) => g.check(workspace, action).await,
            None => Ok(()),
        }
    }
}

/// The environment a deploy of `env` is built for (`0 build --target`). Zero builds only the three
/// built-in environments, so a custom one (R75) is built as `production`; its host, its secrets and
/// its `ever.yml` env entries stay its own.
#[must_use]
pub fn build_target(env: &str) -> &str {
    if ENVIRONMENTS.contains(&env) {
        env
    } else {
        "production"
    }
}

/// Validates an environment name: a built-in one or a custom `[a-z0-9-]{1,40}` (not `branches`,
/// which `ever.yml` reserves).
#[must_use]
pub fn valid_environment(env: &str) -> bool {
    !env.is_empty()
        && env.len() <= 40
        && env != "branches"
        && !env.starts_with('-')
        && env
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One git ref a preview serves (spec 001 D17, R151): what `<project>-<ref>.<zone>` stands for.
///
/// Parsed from what a deploy names (`feature/x`, `refs/heads/feature/x`, `refs/tags/v1.2`,
/// `refs/pull/42/merge`, `refs/merge-requests/42/head`, or a full commit id) after a subset of
/// `git check-ref-format`, so nothing that reaches `git fetch` can be read as an option.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PreviewRef {
    /// A branch, without `refs/heads/`.
    Branch(String),
    /// A tag, without `refs/tags/`.
    Tag(String),
    /// A pull or merge request, by number.
    Pull(u64),
    /// A full commit id (40 or 64 hex, lowercase).
    Commit(String),
}

impl PreviewRef {
    /// Validates and classifies a git ref; `None` when git would refuse it, it could be read as an
    /// option, or it names another kind of ref (`refs/remotes/…`, `refs/notes/…`).
    #[must_use]
    pub fn parse(git_ref: &str) -> Option<Self> {
        if !ref_format_ok(git_ref) {
            return None;
        }
        let hex = git_ref.bytes().all(|b| b.is_ascii_hexdigit());
        if hex && (git_ref.len() == 40 || git_ref.len() == 64) {
            return Some(Self::Commit(git_ref.to_ascii_lowercase()));
        }
        if let Some(name) = git_ref.strip_prefix("refs/heads/") {
            return ref_format_ok(name).then(|| Self::Branch(name.to_owned()));
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return ref_format_ok(name).then(|| Self::Tag(name.to_owned()));
        }
        let request = git_ref
            .strip_prefix("refs/pull/")
            .and_then(|r| r.strip_suffix("/merge").or_else(|| r.strip_suffix("/head")))
            .or_else(|| {
                git_ref
                    .strip_prefix("refs/merge-requests/")
                    .and_then(|r| r.strip_suffix("/head"))
            });
        if let Some(n) = request {
            return (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| n.parse().ok())
                .flatten()
                .filter(|n| *n > 0)
                .map(Self::Pull);
        }
        if git_ref.starts_with("refs/") {
            return None;
        }
        Some(Self::Branch(git_ref.to_owned()))
    }

    /// The stored key: `branch:feature/x`, `tag:v1.2`, `pr:42` or `commit:<sha>`.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::Branch(b) => format!("branch:{b}"),
            Self::Tag(t) => format!("tag:{t}"),
            Self::Pull(n) => format!("pr:{n}"),
            Self::Commit(c) => format!("commit:{c}"),
        }
    }

    /// The ref a stored key names; `None` for anything [`PreviewRef::key`] cannot have written.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        let (kind, rest) = key.split_once(':')?;
        let parsed = match kind {
            "branch" => ref_format_ok(rest).then(|| Self::Branch(rest.to_owned()))?,
            "tag" => ref_format_ok(rest).then(|| Self::Tag(rest.to_owned()))?,
            "pr" => (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                .then(|| rest.parse().ok())
                .flatten()
                .filter(|n| *n > 0)
                .map(Self::Pull)?,
            "commit" => Self::parse(rest).filter(|r| matches!(r, Self::Commit(_)))?,
            _ => return None,
        };
        (parsed.key() == key).then_some(parsed)
    }

    /// A ref as a caller may name it: a stored key (`branch:feature/x`, as `/current` lists it) or
    /// a git ref (`feature/x`, `refs/pull/7/head`). A key never parses as a ref (`:` is not allowed
    /// in one), so the two cannot be confused.
    #[must_use]
    pub fn from_key_or_ref(raw: &str) -> Option<Self> {
        Self::from_key(raw).or_else(|| Self::parse(raw))
    }

    /// The host fragment ([`dns_label`] of the name, `pr-42`, or a commit's first 8 hex); it can be
    /// longer than a label, and [`site_host`] cuts it.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Branch(name) | Self::Tag(name) => dns_label(name),
            Self::Pull(n) => format!("pr-{n}"),
            Self::Commit(c) => c.chars().take(8).collect(),
        }
    }

    /// What the runner fetches: the branch name, `refs/tags/<tag>`, `refs/pull/<n>/head` or the
    /// commit id.
    #[must_use]
    pub fn checkout_ref(&self) -> String {
        match self {
            Self::Branch(b) => b.clone(),
            Self::Tag(t) => format!("refs/tags/{t}"),
            Self::Pull(n) => format!("refs/pull/{n}/head"),
            Self::Commit(c) => c.clone(),
        }
    }

    /// Whether the ref is a branch. Anything else is checked out detached and never pushed to.
    #[must_use]
    pub fn is_branch(&self) -> bool {
        matches!(self, Self::Branch(_))
    }
}

/// The subset of `git check-ref-format` previews accept: at most 255 bytes, no control
/// characters, space or `~ ^ : ? * [ \`, no `..`, `@{` or `//`, no leading `-` or `/`, no trailing
/// `/` or `.`, no component that starts with `.` and no `.lock` suffix.
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "git's `.lock` rule is case-sensitive"
)]
fn ref_format_ok(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 255
        && !r
            .bytes()
            .any(|b| b.is_ascii_control() || b" ~^:?*[\\".contains(&b))
        && !r.contains("..")
        && !r.contains("@{")
        && !r.contains("//")
        && !r.starts_with(['-', '/'])
        && !r.ends_with(['/', '.'])
        && !r.ends_with(".lock")
        && !r
            .split('/')
            .any(|c| c.starts_with('.') || c.ends_with(".lock"))
}

/// What a site serves: an environment, or one preview ref of it (spec 001 D17).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SiteAlias {
    /// The environment (`production`, `preview`, or one from `ever.yml`).
    pub environment: String,
    /// The ref, for a per-ref preview.
    pub preview: Option<PreviewRef>,
}

impl SiteAlias {
    /// The environment itself.
    #[must_use]
    pub fn env(environment: &str) -> Self {
        Self {
            environment: environment.to_owned(),
            preview: None,
        }
    }

    /// The stored ref key: empty for the environment itself.
    #[must_use]
    pub fn ref_key(&self) -> String {
        self.preview
            .as_ref()
            .map(PreviewRef::key)
            .unwrap_or_default()
    }
}

/// What [`site_host`] composes a host from.
#[derive(Debug, Clone, Copy)]
pub struct HostRequest<'a> {
    /// The project's slug (unique per team, so not unique across the installation).
    pub slug: &'a str,
    /// The project id, which keeps hashed hosts apart.
    pub project_id: &'a str,
    /// The environment or preview ref.
    pub alias: &'a SiteAlias,
    /// The hosted zone ([`SHARED_ZONE`], or `localhost` for `hosting-local`).
    pub zone: &'a str,
    /// The installation's label prefix ([`valid_zone_prefix`]): `one-` in production, `one-dev-`
    /// and `one-stage-` on One's own dev and stage, so installations that share a zone never share
    /// a host, and none of them a host of Ever Works' Apps ([`SHARED_ZONE_PREFIX`]).
    pub prefix: &'a str,
    /// Environment names a ref must never take the host of: the built-in ones plus those the
    /// project already holds a host for.
    pub env_names: &'a [&'a str],
    /// Which candidate: 0 is the readable form when it fits, every later one a distinct hash.
    pub attempt: u32,
}

/// The host of a site on a hosted zone (spec 001 D17): `<project>.<zone>` for production,
/// `<project>-<env>.<zone>` for an environment and `<project>-<ref>.<zone>` for a preview ref,
/// always exactly one DNS label under the zone (the wildcard certificate covers one label only).
/// The installation's prefix ([`HostRequest::prefix`]) leads the label: `one-dev-<project>.<zone>`.
///
/// The readable form is used at attempt 0 when it fits in 63 characters and nothing forces a
/// suffix. Otherwise, and at every later attempt, the label is a cut readable prefix plus 6 hex of
/// FNV-1a over the project, environment, ref key and attempt. A ref named like an environment,
/// an empty project or ref fragment, always takes the hashed form, so a branch called `preview`
/// can never take `<project>-preview`. Reservations decide collisions; callers try attempts in
/// order.
#[must_use]
pub fn site_host(r: &HostRequest<'_>) -> String {
    let p = dns_label(r.slug);
    let fragment = match &r.alias.preview {
        Some(preview) => Some(preview.label()),
        None if r.alias.environment == "production" => None,
        None => Some(dns_label(&r.alias.environment)),
    };
    let named_like_an_env = r.alias.preview.is_some()
        && fragment.as_deref().is_some_and(|f| {
            ENVIRONMENTS.contains(&f) || r.env_names.iter().any(|e| dns_label(e) == f)
        });
    let forced = p.is_empty() || fragment.as_deref() == Some("") || named_like_an_env;
    let readable = match &fragment {
        Some(f) => format!("{p}-{f}"),
        None => p.clone(),
    };
    let room_for_label = 63 - r.prefix.len().min(MAX_HOST_PREFIX);
    let label = if r.attempt == 0 && !forced && readable.len() <= room_for_label {
        readable
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let seed = format!(
            "{}/{}/{}#{}",
            r.project_id,
            r.alias.environment,
            r.alias.ref_key(),
            r.attempt
        );
        for b in seed.bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let h = format!("{:06x}", hash & 0x00ff_ffff);
        let rp = cut(fragment.as_deref().unwrap_or(""), 24);
        let room = room_for_label - 7 - if rp.is_empty() { 0 } else { rp.len() + 1 };
        let pp = cut(&p, room);
        [pp.as_str(), rp.as_str(), h.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    };
    let label = format!("{}{label}", r.prefix);
    debug_assert!(is_dns_label(&label), "{label}");
    format!("{label}.{}", r.zone)
}

/// The longest installation prefix ([`valid_host_prefix`]).
pub const MAX_HOST_PREFIX: usize = 16;

/// The hosted installation's zone (spec 001 D17): Ever One's sites and Ever Works' managed Apps
/// share it, one wildcard DNS record for both.
pub const SHARED_ZONE: &str = "ever.app";

/// What every label One gives on [`SHARED_ZONE`] starts with: `one-` in production, `one-dev-` and
/// `one-stage-` on One's own dev and stage. Ever Works never hands out the label `one` or one
/// starting `one-` there, so the two products can never take the same name.
pub const SHARED_ZONE_PREFIX: &str = "one-";

/// The installation prefix when the operator sets none: [`SHARED_ZONE_PREFIX`] on
/// [`SHARED_ZONE`], empty on any other zone (a zone of one's own needs no prefix).
#[must_use]
pub fn default_host_prefix(zone: &str) -> &'static str {
    if zone.eq_ignore_ascii_case(SHARED_ZONE) {
        SHARED_ZONE_PREFIX
    } else {
        ""
    }
}

/// Whether `prefix` may lead every host of an installation on `zone`: [`valid_host_prefix`], and
/// on [`SHARED_ZONE`] it must start with [`SHARED_ZONE_PREFIX`] (`one-`, `one-dev-`), the half of
/// the shared-zone rule this side keeps.
#[must_use]
pub fn valid_zone_prefix(zone: &str, prefix: &str) -> bool {
    valid_host_prefix(prefix)
        && (!zone.eq_ignore_ascii_case(SHARED_ZONE) || prefix.starts_with(SHARED_ZONE_PREFIX))
}

/// Whether `prefix` may lead every host of an installation: empty, or 2 to [`MAX_HOST_PREFIX`]
/// characters of `[a-z0-9-]` that start with a letter or digit and end with exactly one `-`
/// (`dev-`, `stage-`).
#[must_use]
pub fn valid_host_prefix(prefix: &str) -> bool {
    prefix.is_empty()
        || (prefix.len() >= 2
            && prefix.len() <= MAX_HOST_PREFIX
            && prefix.ends_with('-')
            && !prefix.ends_with("--")
            && is_dns_label(&prefix[..prefix.len() - 1]))
}

/// 8 hex naming a preview ref key where its name cannot go (Kubernetes label values, meter ids):
/// FNV-1a, stable across builds and platforms.
#[must_use]
pub fn ref_tag(ref_key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in ref_key.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:08x}", hash & 0xffff_ffff)
}

/// `s` cut to at most `n` characters (ASCII: callers pass [`dns_label`] output), without a trailing `-`.
fn cut(s: &str, n: usize) -> String {
    s.chars()
        .take(n)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// A DNS-label fragment: lowercase; every character outside `[a-z0-9]` (including non-ASCII; no
/// punycode, so no homographs) becomes `-`; runs of `-` collapse; `-` is trimmed at both ends. The
/// result is letters, digits and hyphens only, with no edge hyphen and no `--`. It may be empty or
/// longer than a label.
#[must_use]
pub fn dns_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Whether `s` is one DNS label a host may use: 1 to 63 of `[a-z0-9-]`, no edge hyphen, and no
/// `--` in the third and fourth places (reserved by IDNA, RFC 5891 §4.2.3.1).
#[must_use]
pub fn is_dns_label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.get(2..4) != Some("--")
}

/// Whether `host` is exactly one label under `zone`: the only hosts the zone's wildcard
/// certificate covers (RFC 6125 §6.4.3).
#[must_use]
pub fn is_zone_host(host: &str, zone: &str) -> bool {
    host.strip_suffix(zone)
        .and_then(|h| h.strip_suffix('.'))
        .is_some_and(|label| !label.is_empty() && !label.contains('.'))
}

/// The readable host of a project's environment (spec 001 D17), [`site_host`] at attempt 0 for the
/// environment itself. Without the project id, a label too long for the readable form hashes the
/// environment alone; callers that reserve hosts use [`site_host`] with the project id.
#[must_use]
pub fn hosted_host(project_slug: &str, environment: &str, zone: &str) -> String {
    site_host(&HostRequest {
        slug: project_slug,
        project_id: "",
        alias: &SiteAlias::env(environment),
        zone,
        prefix: "",
        env_names: &ENVIRONMENTS,
        attempt: 0,
    })
}

/// The host to use when [`hosted_host`] is already taken (slugs are unique per team, hosts across
/// the installation): [`site_host`] at attempt 1, a readable prefix plus a stable suffix derived
/// from the project id and environment.
#[must_use]
pub fn fallback_host(
    project_slug: &str,
    project_id: &str,
    environment: &str,
    zone: &str,
) -> String {
    site_host(&HostRequest {
        slug: project_slug,
        project_id,
        alias: &SiteAlias::env(environment),
        zone,
        prefix: "",
        env_names: &ENVIRONMENTS,
        attempt: 1,
    })
}

/// Environment variables a runtime gets, by name (values resolved by `secrets`).
pub type EnvMap = BTreeMap<String, String>;

#[cfg(test)]
mod tests {
    use super::{
        Accepted, DeployRequest, DeployStatus, DeployTarget, HostRequest, PreviewRef, SiteAlias,
        build_target, dns_label, hosted_host, is_dns_label, is_zone_host, site_host,
        valid_environment,
    };
    use ever_one_core::OneError;
    use ever_one_project_registry_api::ProjectRef;

    /// Spec 024 (A-H03-1): the workload seam leaves `DeployTarget` as it was. This target
    /// implements exactly the four methods the trait required before the seam existed, so a new
    /// required method stops this file compiling.
    struct FourMethods;

    #[async_trait::async_trait]
    impl DeployTarget for FourMethods {
        fn id(&self) -> &'static str {
            "four"
        }

        fn can_repoint(&self) -> bool {
            false
        }

        async fn deploy(&self, _request: &DeployRequest) -> Result<Accepted, OneError> {
            Ok(Accepted::default())
        }

        async fn repoint(
            &self,
            _project: &ProjectRef,
            _alias: &SiteAlias,
            _render_id: &str,
        ) -> Result<Option<String>, OneError> {
            Ok(None)
        }
    }

    /// The other half: every method of the set is still there with its signature, the defaulted
    /// `cancel` included, so a removed or changed method stops this file compiling too.
    #[allow(
        dead_code,
        reason = "compiled, never run: the signatures are the assertion"
    )]
    async fn the_method_set<T: DeployTarget>(
        target: &T,
        request: &DeployRequest,
        project: &ProjectRef,
        alias: &SiteAlias,
    ) -> Result<(), OneError> {
        let _: &str = target.id();
        let _: bool = target.can_repoint();
        let _: Accepted = target.deploy(request).await?;
        let _: Option<String> = target.repoint(project, alias, "rnd_1").await?;
        let (): () = target.cancel("dpl_1", Some("job")).await?;
        Ok(())
    }

    #[test]
    fn deploy_target_keeps_its_method_set() {
        let target = FourMethods;
        assert_eq!(target.id(), "four");
        assert!(!target.can_repoint());
        let object: &dyn DeployTarget = &target;
        assert_eq!(object.id(), "four");
    }

    #[test]
    fn a_custom_environment_is_built_as_production() {
        // `0 build --target` takes only the built-in environments (R75's custom ones are not).
        for env in ["production", "preview", "development"] {
            assert_eq!(build_target(env), env);
        }
        assert_eq!(build_target("qa"), "production");
        assert_eq!(build_target("staging-eu"), "production");
    }

    fn preview(slug: &str, git_ref: &str, attempt: u32) -> String {
        site_host(&HostRequest {
            slug,
            project_id: "prj_1",
            alias: &SiteAlias {
                environment: "preview".into(),
                preview: Some(PreviewRef::parse(git_ref).expect(git_ref)),
            },
            zone: "example.net",
            prefix: "",
            env_names: &["production", "preview", "development", "qa"],
            attempt,
        })
    }

    fn label_of(host: &str) -> &str {
        host.strip_suffix(".example.net").expect(host)
    }

    #[test]
    fn hosts_follow_d17_for_refs() {
        assert_eq!(
            preview("acme-careers", "feature/new-header", 0),
            "acme-careers-feature-new-header.example.net"
        );
        assert_eq!(
            preview("acme-careers", "refs/pull/42/merge", 0),
            "acme-careers-pr-42.example.net"
        );
        assert_eq!(
            preview("acme-careers", "refs/merge-requests/42/head", 0),
            "acme-careers-pr-42.example.net"
        );
        let sha = "3f2a9c1d0b0e4f5a6b7c8d9e0f1a2b3c4d5e6f70";
        assert_eq!(
            preview("acme-careers", sha, 0),
            "acme-careers-3f2a9c1d.example.net"
        );
        assert_eq!(
            preview("acme-careers", "refs/tags/v1.2", 0),
            "acme-careers-v1-2.example.net"
        );
    }

    #[test]
    fn the_installation_prefix_leads_every_label() {
        // Envs that share one zone get a prefix each (`example.net` here): `dev-<project>`.
        for attempt in 0..=2 {
            let host = site_host(&HostRequest {
                slug: "acme-careers",
                project_id: "prj_1",
                alias: &SiteAlias::env("production"),
                zone: "example.net",
                prefix: "dev-",
                env_names: &[],
                attempt,
            });
            assert!(host.starts_with("dev-acme-careers"), "{host}");
            assert!(is_zone_host(&host, "example.net"), "{host}");
        }
        let long = "a".repeat(70);
        let host = site_host(&HostRequest {
            slug: &long,
            project_id: "prj_1",
            alias: &SiteAlias::env("production"),
            zone: "example.net",
            prefix: "stage-",
            env_names: &[],
            attempt: 0,
        });
        let label = &host[..host.len() - ".example.net".len()];
        assert!(label.starts_with("stage-") && is_dns_label(label), "{host}");
        for good in ["", "dev-", "stage-", "eu1-"] {
            assert!(super::valid_host_prefix(good), "{good}");
        }
        for bad in [
            "dev",
            "-",
            "dev--",
            "-dev-",
            "Dev-",
            "a.b-",
            "abcdefghijklmnopq-",
        ] {
            assert!(!super::valid_host_prefix(bad), "{bad}");
        }
    }

    #[test]
    fn on_the_shared_zone_every_label_starts_with_one() {
        // Ever One and Ever Works' managed Apps share `ever.app`; Works never hands out `one` or
        // `one-*`, so every One label there starts with `one-`, readable or hashed.
        assert_eq!(super::default_host_prefix(super::SHARED_ZONE), "one-");
        assert_eq!(super::default_host_prefix("EVER.APP"), "one-");
        assert_eq!(super::default_host_prefix("example.net"), "");
        assert_eq!(super::default_host_prefix("sites.example.com"), "");
        for good in ["one-", "one-dev-", "one-stage-", "one-eu1-"] {
            assert!(super::valid_zone_prefix(super::SHARED_ZONE, good), "{good}");
        }
        for bad in [
            "", "dev-", "stage-", "on-", "onedev-", "one", "one--", "x-one-",
        ] {
            assert!(!super::valid_zone_prefix(super::SHARED_ZONE, bad), "{bad}");
        }
        // Any other zone keeps the plain prefix rule.
        for good in ["", "dev-", "one-dev-"] {
            assert!(super::valid_zone_prefix("example.com", good), "{good}");
        }
        assert!(!super::valid_zone_prefix("example.com", "dev"));
        let long = "a".repeat(70);
        for prefix in ["one-", "one-dev-", "one-stage-"] {
            for (slug, alias) in [
                ("www", SiteAlias::env("production")),
                ("api", SiteAlias::env("staging")),
                (long.as_str(), SiteAlias::env("production")),
                ("", SiteAlias::env("production")),
            ] {
                for attempt in 0..=2 {
                    let host = site_host(&HostRequest {
                        slug,
                        project_id: "prj_1",
                        alias: &alias,
                        zone: super::SHARED_ZONE,
                        prefix,
                        env_names: &[],
                        attempt,
                    });
                    assert!(is_zone_host(&host, super::SHARED_ZONE), "{host}");
                    assert!(host.starts_with(prefix), "{host}");
                }
            }
        }
    }

    #[test]
    fn every_host_is_one_dns_label_under_the_zone() {
        let long_slug = format!("{}.{}_{}", "a".repeat(60), "b".repeat(30), "c".repeat(29));
        assert_eq!(long_slug.len(), 121);
        let long_env = "e".repeat(40);
        let slugs = [
            "acme",
            long_slug.as_str(),
            "a__b",
            "___",
            "ÄÖÜ-shop",
            "x",
            "9lives",
        ];
        let refs = [
            "feature/x",
            "ünïcødé/brånch",
            "a__b",
            "_-_",
            "refs/pull/1/head",
            "dependabot/npm_and_yarn/some-very-long-package-name-1.2.3-and-even-more-words-here",
            "preview",
            "QA",
        ];
        for slug in slugs {
            for attempt in 0..=4 {
                for env in ["production", "preview", long_env.as_str()] {
                    let host = site_host(&HostRequest {
                        slug,
                        project_id: "prj_1",
                        alias: &SiteAlias::env(env),
                        zone: "example.net",
                        prefix: "",
                        env_names: &[],
                        attempt,
                    });
                    assert!(is_zone_host(&host, "example.net"), "{host}");
                    assert!(is_dns_label(label_of(&host)), "{host}");
                }
                for r in refs {
                    let host = preview(slug, r, attempt);
                    assert!(is_zone_host(&host, "example.net"), "{host}");
                    assert!(is_dns_label(label_of(&host)), "{host}");
                }
            }
        }
    }

    #[test]
    fn long_refs_keep_a_readable_prefix_and_a_stable_hash() {
        let r = "dependabot/npm_and_yarn/some-very-long-package-name-1.2.3";
        let host = preview("acme-careers-and-jobs-portal", r, 0);
        let label = label_of(&host);
        assert!(
            label.starts_with("acme-careers-and-jobs-portal-dependabot-npm-and-yarn-"),
            "{label}"
        );
        assert_eq!(label.len(), 59, "{label}");
        assert_eq!(host, preview("acme-careers-and-jobs-portal", r, 0));
        assert_ne!(host, preview("acme-careers-and-jobs-portal", r, 1));
    }

    #[test]
    fn refs_that_sanitize_alike_get_distinct_hosts() {
        let a = preview("acme", "Feature/A", 0);
        let b = preview("acme", "feature-a", 0);
        // Both read as `acme-feature-a`; the reservation gives it to the first, and the second's
        // next attempt hashes its own key, so the two can never share a host.
        assert_eq!(a, b);
        assert_ne!(
            preview("acme", "Feature/A", 1),
            preview("acme", "feature-a", 1)
        );
        assert_eq!(
            preview("acme", "feature-a", 1),
            preview("acme", "feature-a", 1)
        );
    }

    #[test]
    fn refs_named_like_an_environment_never_take_its_host() {
        for (r, env_host) in [
            ("preview", "acme-preview.example.net"),
            ("refs/heads/development", "acme-development.example.net"),
            ("qa", "acme-qa.example.net"),
            ("Preview", "acme-preview.example.net"),
        ] {
            for attempt in 0..=4 {
                let host = preview("acme", r, attempt);
                assert_ne!(host, env_host, "{r}");
                assert!(host.starts_with("acme-"), "{host}");
            }
        }
        // A ref fragment that sanitizes to nothing takes the hashed form too.
        assert_eq!(
            preview("acme", "_", 0).len(),
            "acme-".len() + 6 + ".example.net".len()
        );
    }

    #[test]
    fn refs_are_checked_like_git_check_ref_format() {
        for bad in [
            "",
            "-x",
            "--upload-pack=evil",
            "/x",
            "x/",
            "x.",
            "a..b",
            "a@{b",
            "a//b",
            "x.lock",
            "a/.hidden",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[b",
            "a\\b",
            "a\tb",
            "refs/remotes/origin/x",
            "refs/heads/-x",
            "refs/pull/x/head",
            "refs/pull/0/head",
            "refs/pull/42",
        ] {
            assert_eq!(PreviewRef::parse(bad), None, "{bad:?}");
        }
        assert!(PreviewRef::parse(&"a".repeat(256)).is_none());
        assert_eq!(
            PreviewRef::parse("refs/heads/feature/x"),
            Some(PreviewRef::Branch("feature/x".into()))
        );
        assert_eq!(
            PreviewRef::parse("refs/tags/v1.2"),
            Some(PreviewRef::Tag("v1.2".into()))
        );
        assert_eq!(
            PreviewRef::parse("refs/pull/42/head"),
            Some(PreviewRef::Pull(42))
        );
        let upper = "3F2A9C1D0B0E4F5A6B7C8D9E0F1A2B3C4D5E6F70";
        assert_eq!(
            PreviewRef::parse(upper),
            Some(PreviewRef::Commit(upper.to_ascii_lowercase()))
        );
        for r in [
            "feature/x",
            "refs/tags/v1.2",
            "refs/pull/7/merge",
            "3f2a9c1d0b0e4f5a6b7c8d9e0f1a2b3c4d5e6f70",
        ] {
            let parsed = PreviewRef::parse(r).unwrap();
            assert_eq!(PreviewRef::from_key(&parsed.key()), Some(parsed), "{r}");
        }
        assert_eq!(PreviewRef::from_key("branch:-x"), None);
        // A branch name at the 255-byte limit keeps working through its key.
        let long = "b".repeat(255);
        let parsed = PreviewRef::parse(&long).unwrap();
        assert_eq!(PreviewRef::from_key(&parsed.key()), Some(parsed));
        assert_eq!(
            PreviewRef::from_key_or_ref("branch:feature/x"),
            PreviewRef::from_key_or_ref("feature/x")
        );
        assert_eq!(PreviewRef::from_key("commit:main"), None);
        assert_eq!(PreviewRef::from_key("pr:07"), None);
        assert_eq!(PreviewRef::Pull(7).checkout_ref(), "refs/pull/7/head");
        assert!(!PreviewRef::Tag("v1".into()).is_branch());
    }

    #[test]
    fn environment_hosts_never_exceed_63() {
        let slug = "s".repeat(120);
        let long_env = "e".repeat(40);
        for env in ["production", "preview", long_env.as_str()] {
            let host = hosted_host(&slug, env, "example.net");
            assert!(is_dns_label(label_of(&host)), "{host}");
            let fallback = super::fallback_host(&slug, "prj_1", env, "example.net");
            assert!(is_dns_label(label_of(&fallback)), "{fallback}");
            assert_ne!(host, fallback);
        }
        assert!(!is_zone_host("a.b.example.net", "example.net"));
        assert!(!is_zone_host(".example.net", "example.net"));
        assert!(!is_zone_host("evilexample.net", "example.net"));
        assert!(is_zone_host("a.example.net", "example.net"));
        assert_eq!(dns_label("--A__b..C--"), "a-b-c");
        assert!(!is_dns_label("ab--c"));
        assert!(is_dns_label("a--b"));
    }

    #[test]
    fn terminal_statuses() {
        assert!(DeployStatus::Ready.is_terminal());
        assert!(!DeployStatus::Building.is_terminal());
        assert_eq!(
            DeployStatus::parse("cancelled"),
            Some(DeployStatus::Canceled)
        );
    }

    #[test]
    fn hosts_follow_d17() {
        assert_eq!(
            hosted_host("acme-careers", "production", "example.net"),
            "acme-careers.example.net"
        );
        assert_eq!(
            hosted_host("acme_careers", "preview", "example.net"),
            "acme-careers-preview.example.net"
        );
        assert!(valid_environment("qa"));
        assert!(!valid_environment("branches"));
        let a = super::fallback_host("acme", "p1", "production", "example.net");
        assert!(a.starts_with("acme-") && a.ends_with(".example.net"), "{a}");
        assert_ne!(
            a,
            super::fallback_host("acme", "p2", "production", "example.net")
        );
        assert_eq!(
            a,
            super::fallback_host("acme", "p1", "production", "example.net")
        );
    }
}
