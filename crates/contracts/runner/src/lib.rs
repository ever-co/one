//! `ever-one-runner-api` — where hosted work runs (spec 001 D4, D10): Zero's
//! `DurableExecutionProvider` as a Rust contract, one-to-one (rule R102).
//!
//! A [`Runner`] starts a job (a console session's PTY, a re-bake, a task) somewhere —
//! `runner-local` (a child process, the self-host default), `runner-docker`, `runner-k8s` (a
//! Kubernetes Job, the hosted default), `runner-triggerdev` — and reports its state. The job runs
//! the `ever-one runner` agent, which dials back to the platform's relay with a per-job token; the
//! relay, not the runner, carries the bytes, so every runner attaches the same way.
//!
//! So there is no `Runner::attach` here: the attach channel is the relay. [`JobHandle::ready`]
//! still follows Zero's contract (true once the job is up and can stream), and what gates the PTY
//! is the agent dialling the relay: until it has, the relay refuses input and only keeps the size.
//!
//! **The job's environment is explicit** ([`JobSpec::env`]): nothing is inherited from the platform
//! process. (Passing the whole worker environment — database URL, App private key — to the agent is
//! the bug this field exists to make impossible.)

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Why a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndedReason {
    /// It finished.
    Completed,
    /// It failed.
    Crashed,
    /// Someone ended it.
    Closed,
}

/// A job's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    /// Scheduled, not yet running.
    Starting,
    /// Running.
    Running,
    /// Finished.
    Ended,
}

/// The repository a job works on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataRepoRef {
    /// Host (`github`).
    pub host: String,
    /// Owner.
    pub owner: String,
    /// Name.
    pub name: String,
}

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// `console`, `rebake`, `task`.
    pub kind: String,
    /// A stable reference (the console session id, a re-bake key) — also the idempotency key.
    pub job_ref: String,
    /// The repository, when the job works on one.
    pub data_repo: Option<DataRepoRef>,
    /// The **complete** environment of the job (nothing is inherited).
    pub env: BTreeMap<String, String>,
    /// Extra structured payload for runners that need it.
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// A started job (055 `DurableJobHandle`, in its field order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobHandle {
    /// The runner's id for it (pid, container id, Job name, run id).
    pub id: String,
    /// Which runner.
    pub runner: String,
    /// True once the job is up and can stream; it gates attach (055 FR-004, FR-005). Never true
    /// unless `state` is `running`. A handle without it (an older peer) reads as not ready.
    #[serde(default)]
    pub ready: bool,
    /// Lifecycle.
    pub state: JobState,
    /// Why it ended.
    pub ended_reason: Option<EndedReason>,
}

impl JobHandle {
    /// A handle whose readiness follows its state (`running` is ready), the rule every Zero
    /// provider uses.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        runner: impl Into<String>,
        state: JobState,
        ended_reason: Option<EndedReason>,
    ) -> Self {
        Self {
            id: id.into(),
            runner: runner.into(),
            ready: state == JobState::Running,
            state,
            ended_reason,
        }
    }

    /// Narrows readiness where the runner knows more than the state: a running job that cannot
    /// stream yet (a pod not Ready, a paused container). It never makes a job ready that is not
    /// running.
    #[must_use]
    pub fn ready_when(mut self, ready: bool) -> Self {
        self.ready = ready && self.state == JobState::Running;
        self
    }
}

/// Somewhere jobs run.
#[async_trait]
pub trait Runner: Send + Sync {
    /// Stable token (`local`, `docker`, `k8s`, `triggerdev`).
    fn id(&self) -> &str;

    /// The job kinds it accepts.
    fn kinds(&self) -> &[&'static str] {
        &["console", "rebake", "task"]
    }

    /// Starts a job. Starting the same `job_ref` twice must not start two jobs.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when the runner lacks what it needs; upstream failures.
    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError>;

    /// The job's current state.
    ///
    /// # Errors
    /// Upstream failures; [`OneError::NotFound`] for an unknown id.
    async fn status(&self, id: &str) -> Result<JobHandle, OneError>;

    /// Ends a job (idempotent): `Ok` for one that has already ended or is gone.
    ///
    /// # Errors
    /// Upstream failures, a refused stop included: the caller asks again on an error, so an `Ok`
    /// for a job that still runs leaves it running.
    async fn end(&self, id: &str, reason: EndedReason) -> Result<(), OneError>;
}

/// Starts `spec` on `runner`, refusing a kind the runner does not advertise in
/// [`Runner::kinds`]: an unsupported kind is reported, never faked (055 FR-002).
///
/// # Errors
/// [`OneError::Invalid`] (`unsupported-kind: …`); the runner's own.
pub async fn start_checked(runner: &dyn Runner, spec: &JobSpec) -> Result<JobHandle, OneError> {
    if !runner.kinds().contains(&spec.kind.as_str()) {
        return Err(OneError::invalid(format!(
            "unsupported-kind: the `{}` runner does not run `{}` jobs",
            runner.id(),
            spec.kind
        )));
    }
    runner.start(spec).await
}

/// A family of runners named by a prefix and built on demand: `byo:<server>` is one per connected
/// server, which no registry built at start-up could list.
pub trait RunnerResolver: Send + Sync {
    /// The id prefix this family answers for (`byo:`).
    fn prefix(&self) -> &'static str;

    /// The runner for `id` (which starts with [`RunnerResolver::prefix`]), `None` when `id` is
    /// malformed. Whether the target exists is checked when a job starts.
    fn resolve(&self, id: &str) -> Option<Arc<dyn Runner>>;
}

/// The registry of configured runners.
#[derive(Clone, Default)]
pub struct Runners {
    inner: Arc<RwLock<Vec<Arc<dyn Runner>>>>,
    resolvers: Arc<RwLock<Vec<Arc<dyn RunnerResolver>>>>,
}

impl std::fmt::Debug for Runners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runners").field("ids", &self.ids()).finish()
    }
}

impl Runners {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a runner (replacing one with the same id).
    pub fn register(&self, runner: Arc<dyn Runner>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|r| r.id() != runner.id());
        list.push(runner);
    }

    /// Adds a family of runners named by a prefix.
    pub fn add_resolver(&self, resolver: Arc<dyn RunnerResolver>) {
        let mut list = self
            .resolvers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        list.retain(|r| r.prefix() != resolver.prefix());
        list.push(resolver);
    }

    /// A runner by id: a registered one, else one a resolver builds for its prefix.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn Runner>> {
        let registered = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|r| r.id() == id)
            .cloned();
        registered.or_else(|| {
            let resolver = self
                .resolvers
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|r| id.starts_with(r.prefix()))
                .cloned()?;
            resolver.resolve(id)
        })
    }

    /// Every runner id, in registration order.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|r| r.id().to_owned())
            .collect()
    }

    /// Precedence everywhere (R45): the project's choice, then the workspace's, then the
    /// installation default, then the runner registered **last**: `local` registers first and an
    /// isolating runner (Docker, Kubernetes, Trigger.dev) after it, so an installation that has
    /// one never falls back to running sessions inside its own process.
    #[must_use]
    pub fn select(&self, wanted: &[Option<&str>]) -> Option<Arc<dyn Runner>> {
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
}

/// Which runner a team or project chose (the `compute` plugin fills it; R45 precedence: the
/// project's choice, then the team's).
#[async_trait]
pub trait RunnerChoice: Send + Sync {
    /// The chosen runner id for `project_id` in `workspace`, `None` when nothing is chosen.
    ///
    /// # Errors
    /// Storage failures.
    async fn runner_for(
        &self,
        workspace: ever_one_core::WorkspaceId,
        project_id: Option<&str>,
    ) -> Result<Option<String>, OneError>;
}

/// The slot `compute` fills, so `console` (and later re-bakes) honour the selection without
/// depending on it.
#[derive(Clone, Default)]
pub struct RunnerSelection {
    inner: ever_one_core::BoundSlot<dyn RunnerChoice>,
}

ever_one_core::single_provider_slot!(RunnerSelection, inner, dyn RunnerChoice);

impl std::fmt::Debug for RunnerSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerSelection").finish_non_exhaustive()
    }
}

impl RunnerSelection {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the choice.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, choice: Arc<dyn RunnerChoice>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(choice)
    }

    /// The chosen runner (none without a `compute` plugin).
    ///
    /// # Errors
    /// The choice's.
    pub async fn runner_for(
        &self,
        workspace: ever_one_core::WorkspaceId,
        project_id: Option<&str>,
    ) -> Result<Option<String>, OneError> {
        let choice = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match choice {
            Some(c) => c.runner_for(workspace, project_id).await,
            None => Ok(None),
        }
    }
}

/// The environment variables every runner job receives so the agent can dial back.
pub mod agent_env {
    /// The relay's WebSocket URL for this job (`wss://…/rt/console/<id>?role=runner`).
    pub const URL: &str = "ONE_RUNNER_URL";
    /// The per-job bearer token (only its hash is stored).
    pub const TOKEN: &str = "ONE_RUNNER_TOKEN";
    /// The command the agent runs in the PTY (`0` by default — spec 001 D20).
    pub const COMMAND: &str = "ONE_RUNNER_COMMAND";
    /// The clone URL of the data repo (carries a short-lived token).
    pub const CLONE_URL: &str = "ONE_RUNNER_CLONE_URL";
    /// The branch to check out and push back to (or, with [`DETACHED`], the ref to fetch).
    pub const BRANCH: &str = "ONE_RUNNER_BRANCH";
    /// `1`: [`BRANCH`] is a tag, a pull or merge request or a commit, checked out detached and
    /// never pushed to (per-ref previews, spec 012).
    pub const DETACHED: &str = "ONE_RUNNER_DETACHED";
    /// Push changes under `.ever/` and `content/` back as the person when the session ends.
    pub const PUSH_BACK: &str = "ONE_RUNNER_PUSH_BACK";
    /// Commit author name / email for pushed-back changes (the person, not a bot).
    pub const AUTHOR_NAME: &str = "ONE_RUNNER_AUTHOR_NAME";
    /// See [`AUTHOR_NAME`].
    pub const AUTHOR_EMAIL: &str = "ONE_RUNNER_AUTHOR_EMAIL";
    /// `console` (default: a PTY on the relay) or `task` (a command whose output, artifact and
    /// result go to [`CALLBACK`]).
    pub const MODE: &str = "ONE_RUNNER_MODE";
    /// Task mode: the callback base — `<base>/log`, `<base>/artifact`, `<base>/result`.
    pub const CALLBACK: &str = "ONE_RUNNER_CALLBACK";
    /// Task mode: a directory (relative to the checkout) uploaded as a `.tar.gz` on success.
    pub const ARTIFACT: &str = "ONE_RUNNER_ARTIFACT";
    /// The paths pushed back (space-separated; default `.ever content`). `a|b|c` is a group of
    /// alternatives: the tracked members only, or, when none is tracked, the ones present.
    pub const PUSH_PATHS: &str = "ONE_RUNNER_PUSH_PATHS";
    /// Task mode: `1` installs the project's dependencies (lockfile first, scripts off) before
    /// the command.
    pub const INSTALL: &str = "ONE_RUNNER_INSTALL";
    /// Exact program arguments as a JSON array (overrides splitting [`COMMAND`]).
    pub const ARGV: &str = "ONE_RUNNER_ARGV";
}

/// The job events a console session reports on the relay (R60): a `log` frame whose `data` is the
/// JSON string `{"name": <one of these>, "data": {…}}`. A closed set, so the agent, the console and
/// the page agree; `data` never holds file contents or credentials.
pub mod relay_events {
    /// The checkout, before the program starts: `{ok, result: "cloned" | "no-repository" |
    /// "failed"}`.
    pub const CHECKOUT: &str = "checkout";
    /// A writer's mid-session save (R64): `{ok, result?: "pushed" | "nothing-to-commit" |
    /// "disabled" | "no-checkout"}`.
    pub const SAVE: &str = "save";
    /// The push-back after the program exits, before `exit`: `{ok, result?: "pushed" |
    /// "nothing-to-commit" | "disabled"}`; `ok: false` when it failed.
    pub const PUSH_BACK: &str = "push-back";
    /// The platform ended the session, right before its `exit`: `{why: "idle" | "max-duration"
    /// | "never-started" | "never-ready" | "runner-lost" | "ended-by-member"}`.
    pub const ENDED: &str = "ended";
}

/// The variables the job's **program** receives (they reach `0`, and the `0 ui` the runner starts
/// beside it; [`agent_env`] never does). The platform writes them last, after `pass_env` and the
/// variables a project declares, so neither can replace them (spec 009 decision 9).
pub mod program_env {
    /// The Ever host `0` asks who it runs as: an origin such as `https://one-app.ever.co`.
    pub const AUTH_URL: &str = "EVER_AUTH_URL";
    /// The job's identity token (`onej_…`): valid only on `/v1/ever-auth/*`, only while the job
    /// lives. (A console session's token also opens the deprecated `GET /v1/console/identity`
    /// while the console keeps it, which never hands out a Git token when `ever-auth` answers.)
    pub const AUTH_TOKEN: &str = "EVER_AUTH_TOKEN";
    /// Names the platform reserves in every program environment.
    pub const RESERVED_PREFIX: &str = "EVER_AUTH_";
}

/// Who a live job runs as: what a job identity token stands for (rule R109).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobIdentity {
    /// `console`, `task` or `rebake`.
    pub kind: &'static str,
    /// The console session id or task id.
    pub job_ref: String,
    /// The team the job runs in.
    pub workspace: WorkspaceId,
    /// The person the job runs as (who started it).
    pub account: AccountId,
    /// The project it works on, if any.
    pub project_id: Option<String>,
    /// The job's hard stop (`created_at + max_minutes`).
    pub expires_at: Option<OffsetDateTime>,
    /// Whether the job may receive the person's own Git token. False for work started from a
    /// team's single sign-on session: that session reaches the team only, never the person's
    /// account-level credentials (spec 011 T-b).
    pub git: bool,
}

/// Answers for the identity tokens of one kind of job (the plugin that owns the job stores them).
#[async_trait]
pub trait JobIdentityResolver: Send + Sync {
    /// Who a **live** job runs as, by the SHA-256 of its identity token; `None` when the token is
    /// unknown or the job has ended.
    ///
    /// # Errors
    /// Storage failures.
    async fn resolve(&self, token_hash: &str) -> Result<Option<JobIdentity>, OneError>;
}

/// The job identity registry: `console` and `tasks` register a resolver for their jobs; the
/// `ever-auth` plugin sets the URL jobs reach it on. Without that URL (no `ever-auth` in the build)
/// jobs get no `EVER_AUTH_*`. The URL is a single-provider slot: another plugin's copy cannot set
/// it, so no plugin sends jobs' tokens elsewhere.
#[derive(Clone, Default)]
pub struct JobIdentities {
    resolvers: Arc<RwLock<Vec<Arc<dyn JobIdentityResolver>>>>,
    auth_url: ever_one_core::BoundSlot<JobAuthUrl>,
}

/// The origin jobs reach the identity adapter on: [`JobIdentities`]' single-provider slot, which
/// the `ever-auth` plugin fills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobAuthUrl(pub String);

impl ever_one_core::SingleProvider for JobIdentities {
    type Provider = JobAuthUrl;

    fn slot(&self) -> &ever_one_core::BoundSlot<JobAuthUrl> {
        &self.auth_url
    }

    /// The same resolvers (any plugin registers its own), with `auth_url`.
    fn with_slot(&self, auth_url: ever_one_core::BoundSlot<JobAuthUrl>) -> Self {
        Self {
            resolvers: Arc::clone(&self.resolvers),
            auth_url,
        }
    }
}

impl std::fmt::Debug for JobIdentities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobIdentities")
            .field("auth_url", &self.auth_url())
            .finish_non_exhaustive()
    }
}

impl JobIdentities {
    /// The prefix every job identity token carries.
    pub const TOKEN_PREFIX: &'static str = "onej_";

    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a resolver.
    pub fn register(&self, resolver: Arc<dyn JobIdentityResolver>) {
        self.resolvers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(resolver);
    }

    /// Sets the origin jobs reach the identity adapter on.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the URL; the URL is unchanged.
    pub fn set_auth_url(&self, url: String) -> Result<(), OneError> {
        self.auth_url.install(Arc::new(JobAuthUrl(url)))
    }

    /// The origin jobs reach the identity adapter on; `None` when there is no adapter.
    #[must_use]
    pub fn auth_url(&self) -> Option<String> {
        self.auth_url.get().map(|url| url.0.clone())
    }

    /// Who the job behind `raw` runs as: `None` unless `raw` is a job token (`onej_…`) a resolver
    /// knows for a live job. `hash` is how tokens are stored (`ever_one_auth::tokens::hash`).
    ///
    /// # Errors
    /// A resolver's storage failure.
    pub async fn resolve(
        &self,
        raw: &str,
        hash: impl Fn(&str) -> String,
    ) -> Result<Option<JobIdentity>, OneError> {
        if !raw.starts_with(Self::TOKEN_PREFIX) {
            return Ok(None);
        }
        let token_hash = hash(raw);
        let resolvers = self
            .resolvers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for resolver in resolvers {
            if let Some(identity) = resolver.resolve(&token_hash).await? {
                return Ok(Some(identity));
            }
        }
        Ok(None)
    }
}

/// Work that runs to completion on a runner (a render build, `0 plugins …`), Zero's `rebake` and
/// `task` kinds: the platform's side of the agent's task mode.
#[derive(Debug, Clone, Default)]
pub struct TaskSpec {
    /// The task's id, chosen by the caller so it can record what it waits for before the task
    /// starts (a fast task can finish first). A lowercase ULID; `None` lets the service choose.
    pub id: Option<String>,
    /// What the task is for (`render`, `plugins`): the `task.finished` event carries it back.
    pub purpose: String,
    /// The workspace.
    pub workspace: ever_one_core::WorkspaceId,
    /// The project whose repository is checked out (as `actor`), if any.
    pub project_id: Option<String>,
    /// Who it runs as (clone, push-back, attribution).
    pub actor: Option<ever_one_core::AccountId>,
    /// The actor started this work themselves (a deploy, a change or a run they asked for), so
    /// its program may ask who it runs as: [`program_env`] (spec 009). Work the platform starts
    /// that only *runs as* someone (a data-repo re-bake as the project's creator, the census
    /// after a member's change) leaves it `false`, and its program gets no identity: the person
    /// it is attributed to never chose to run that code.
    pub started_by_actor: bool,
    /// Started from a team's single sign-on session: the program never gets the person's own Git
    /// token (no token in the clone URL, none from `ever-auth`), since that session reaches the
    /// team only (spec 011 T-b). A private repository then needs the person's full sign-in.
    pub scoped: bool,
    /// The command (whitespace-split; no shell).
    pub command: String,
    /// Exact arguments instead of splitting `command` (for arguments with spaces, JSON options).
    pub argv: Vec<String>,
    /// A ref to check out instead of the project's branch.
    pub git_ref: Option<String>,
    /// A directory to upload as the task's artifact when it succeeds.
    pub artifact: Option<String>,
    /// Paths to push back as the person afterwards (empty: no push-back). `a|b|c` is a group of
    /// alternatives (lockfiles): the tracked members, or the present ones when none is tracked.
    pub push_paths: Vec<String>,
    /// Install the project's dependencies first, from its lockfile with install scripts off (a
    /// command that reads the plugins in `node_modules`, like `0 plugin list`).
    pub install_deps: bool,
    /// Extra environment (resolved secrets, settings) — nothing else is inherited.
    pub env: BTreeMap<String, String>,
    /// Opaque facts returned with `task.finished`.
    pub payload: serde_json::Value,
}

/// A started task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHandle {
    /// The task id.
    pub id: String,
    /// The runner it runs on.
    pub runner: String,
}

/// The event a task's completion publishes (on `tasks:<workspace>`), with
/// `{id, purpose, payload, ok, exit_code, artifact, result}`.
pub const TASK_FINISHED: &str = "task.finished";

/// Starts tasks.
#[async_trait]
pub trait TaskService: Send + Sync {
    /// Starts `spec` on the selected runner.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a runner; runner failures.
    async fn start(&self, spec: TaskSpec) -> Result<TaskHandle, OneError>;

    /// Stops a task that has not finished; it then finishes as failed (`canceled`).
    ///
    /// # Errors
    /// Storage or runner failures.
    async fn cancel(&self, task_id: &str) -> Result<(), OneError>;
}

/// The slot the `tasks` plugin fills.
#[derive(Clone, Default)]
pub struct Tasks {
    inner: ever_one_core::BoundSlot<dyn TaskService>,
}

ever_one_core::single_provider_slot!(Tasks, inner, dyn TaskService);

impl std::fmt::Debug for Tasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tasks").finish_non_exhaustive()
    }
}

impl Tasks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the service.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, service: Arc<dyn TaskService>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(service)
    }

    /// Starts a task.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a `tasks` plugin; the service's.
    pub async fn start(&self, spec: TaskSpec) -> Result<TaskHandle, OneError> {
        let service = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no task runner is installed".into()))?;
        service.start(spec).await
    }

    /// Cancels a task (nothing to do without a `tasks` plugin).
    ///
    /// # Errors
    /// The service's.
    pub async fn cancel(&self, task_id: &str) -> Result<(), OneError> {
        let service = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match service {
            Some(s) => s.cancel(task_id).await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{AccountId, OneError, WorkspaceId};

    use super::{
        EndedReason, JobHandle, JobIdentities, JobIdentity, JobIdentityResolver, JobSpec, JobState,
        Runner, Runners, start_checked,
    };

    /// Knows one token hash.
    struct Known(String, JobIdentity);

    #[async_trait]
    impl JobIdentityResolver for Known {
        async fn resolve(&self, token_hash: &str) -> Result<Option<JobIdentity>, OneError> {
            Ok((token_hash == self.0).then(|| self.1.clone()))
        }
    }

    /// A plugin's copy shares the resolvers (each plugin registers its own), and only `ever-auth`'s
    /// sets the URL jobs reach the adapter on: no other plugin sends jobs' tokens elsewhere.
    #[tokio::test]
    async fn only_the_adapters_copy_sets_the_url_jobs_reach_it_on() {
        use ever_one_core::SingleProvider as _;
        let root = JobIdentities::new();
        let auth = root.bound_as_provider("ever-auth").unwrap();
        let tasks = root.bound_to("tasks").unwrap();
        auth.set_auth_url("https://one-app.ever.co".into()).unwrap();
        let refused = tasks
            .set_auth_url("https://elsewhere.example".into())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("not-the-provider") && refused.contains("`tasks`"),
            "{refused}"
        );
        assert!(refused.contains("JobAuthUrl"), "{refused}");
        for copy in [&root, &auth, &tasks] {
            assert_eq!(copy.auth_url().as_deref(), Some("https://one-app.ever.co"));
        }
        let identity = JobIdentity {
            kind: "task",
            job_ref: "t1".into(),
            workspace: WorkspaceId::new(),
            account: AccountId::new(),
            project_id: None,
            expires_at: None,
            git: true,
        };
        tasks.register(Arc::new(Known("h:onej_abc".into(), identity.clone())));
        assert_eq!(
            root.resolve("onej_abc", |raw: &str| format!("h:{raw}"))
                .await
                .unwrap(),
            Some(identity),
            "the resolvers are shared"
        );
    }

    #[tokio::test]
    async fn job_identities_route_only_onej_tokens() {
        let hash = |raw: &str| format!("h:{raw}");
        let identity = JobIdentity {
            kind: "task",
            job_ref: "t1".into(),
            workspace: WorkspaceId::new(),
            account: AccountId::new(),
            project_id: None,
            expires_at: None,
            git: true,
        };
        let registry = JobIdentities::new();
        assert_eq!(registry.auth_url(), None, "no adapter, no URL");
        registry.register(Arc::new(Known("h:onej_abc".into(), identity.clone())));
        registry.register(Arc::new(Known("h:one_x_y".into(), identity.clone())));
        assert_eq!(
            registry.resolve("onej_abc", hash).await.unwrap(),
            Some(identity)
        );
        assert_eq!(registry.resolve("onej_other", hash).await.unwrap(), None);
        // An API key is never asked about, even if some resolver knew its hash.
        assert_eq!(registry.resolve("one_x_y", hash).await.unwrap(), None);
        registry
            .set_auth_url("https://one-app.ever.co".into())
            .unwrap();
        assert_eq!(
            registry.clone().auth_url().as_deref(),
            Some("https://one-app.ever.co"),
            "clones share the registry"
        );
    }

    struct R(&'static str);

    #[async_trait]
    impl Runner for R {
        fn id(&self) -> &str {
            self.0
        }
        fn kinds(&self) -> &[&'static str] {
            &["console", "task"]
        }
        async fn start(&self, _: &JobSpec) -> Result<JobHandle, OneError> {
            Ok(JobHandle::new("1", self.0, JobState::Starting, None))
        }
        async fn status(&self, _: &str) -> Result<JobHandle, OneError> {
            Err(OneError::not_found("job"))
        }
        async fn end(&self, _: &str, _: EndedReason) -> Result<(), OneError> {
            Ok(())
        }
    }

    #[test]
    fn selection_follows_precedence_then_falls_back() {
        let runners = Runners::new();
        runners.register(Arc::new(R("local")));
        runners.register(Arc::new(R("k8s")));
        assert_eq!(
            runners.select(&[Some("k8s"), Some("local")]).unwrap().id(),
            "k8s"
        );
        assert_eq!(
            runners
                .select(&[Some("rivet"), None, Some("local")])
                .unwrap()
                .id(),
            "local"
        );
        // Nothing chosen: the isolating runner registered after `local`, never the server itself.
        assert_eq!(runners.select(&[None]).unwrap().id(), "k8s");
    }

    #[test]
    fn ready_only_ever_goes_with_running() {
        let running = JobHandle::new("j", "k8s", JobState::Running, None);
        assert!(running.ready, "running is ready (every 055 provider)");
        assert!(
            !running.clone().ready_when(false).ready,
            "a pod not Ready yet"
        );
        for (state, reason) in [
            (JobState::Starting, None),
            (JobState::Ended, Some(EndedReason::Completed)),
        ] {
            let h = JobHandle::new("j", "k8s", state, reason).ready_when(true);
            assert!(!h.ready, "{state:?} is never ready");
        }
        // 055's field order and names; a handle from an older peer (no `ready`) is not ready.
        assert_eq!(
            serde_json::to_string(&running).unwrap(),
            r#"{"id":"j","runner":"k8s","ready":true,"state":"running","ended_reason":null}"#
        );
        let old: JobHandle = serde_json::from_str(
            r#"{"id":"j","runner":"k8s","state":"running","ended_reason":null}"#,
        )
        .unwrap();
        assert!(!old.ready);
    }

    #[tokio::test]
    async fn an_unsupported_kind_is_refused_not_faked() {
        let spec = |kind: &str| JobSpec {
            kind: kind.into(),
            job_ref: "r".into(),
            data_repo: None,
            env: std::collections::BTreeMap::new(),
            payload: serde_json::Value::Null,
        };
        let runner = R("byo");
        assert_eq!(
            start_checked(&runner, &spec("console")).await.unwrap().id,
            "1"
        );
        let refused = start_checked(&runner, &spec("rebake")).await.unwrap_err();
        assert!(
            matches!(&refused, OneError::Invalid(why) if why.starts_with("unsupported-kind:")),
            "{refused:?}"
        );
    }
}
