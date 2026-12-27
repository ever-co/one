//! `builder-node` — builds on servers (spec 032 / H11 decision 6).
//!
//! The `node` [`BuildExecutor`]: a build runs on a node's agent, which keeps the node's buildkitd
//! and a client container per build (the agent's `build` module). This plugin only talks to the
//! agent, over H04's link, with the `build.*` commands of [`ever_one_build_api::node`]:
//!
//! - `start` keeps the job under a one-time lease and sends `build.run` with the lease, once per
//!   key (the agent answers the same build for the same id). **No command carries a secret** (H04
//!   decision 12): the agent asks for the job (`build.job`), and [`Jobs`] answers only the server
//!   the build was placed on, until the build's first events, for at most 15 minutes;
//! - `events` pages `build.events` by cursor; `cancel` sends `build.cancel`; `prune_cache` sends
//!   `build.prune` to every builder node of the scope's workspace;
//! - `builders` offers the scheduler (decisions 2 and 4) the workspace's linked nodes whose agent
//!   reports the target capability `build`: a node labelled `ever.role=builder` is a **builder
//!   node** with its slots; any other is a **target** builder, for the builds of resources placed
//!   on it under `builds.placement: target-fallback`, with one slot and buildkitd capped.
//!
//! A build needs the client image (`ever-one-builder`) by digest: `ONE_BUILDER_IMAGE`, or the
//! plugin's `client_image` setting. Until one is set, the executor offers no builder, so builds go
//! to the other executors. buildkitd's image defaults to [`BUILDKIT_IMAGE`]
//! (`ONE_BUILDKIT_IMAGE` or `buildkit_image` to change it).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_build_api::node::{
    self, BuildRef, Buildkit, EventsAsk, JobAnswer, JobAsk, PruneAsk, RunBuild, Started,
};
use ever_one_build_api::{
    Assignment, BuildExecutor, BuildExecutors, BuildHandle, BuildJob, BuilderInfo, BuilderTier,
    EventPage, ExecutorError, PruneReport, PruneScope,
};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{
    AgentCallError, AgentLink, CallContext, IdempotencyKey, TargetDirectory, TargetError,
    TargetKind, TargetRow,
};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("builder-node"),
    name: "Builds on servers",
    version: "0.1.0",
    description: "Run builds on your servers through the node agent: BuildKit beside a client container per build, never the engine's socket.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_BUILDER_IMAGE", "ONE_BUILDKIT_IMAGE"],
    storage: &[],
};

/// The executor kind.
pub const KIND: &str = "node";

/// `BuildKit` v0.27.1 (Apache-2.0), the multi-architecture index, by digest.
pub const BUILDKIT_IMAGE: &str =
    "moby/buildkit:v0.27.1@sha256:1e110c71d389d6d24f67b9438e2f7b8da749a6ff407b22a1631e025c95599368";

/// The plugin's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The client image (`ever-one-builder`), by digest.
    #[serde(default)]
    pub client_image: Option<String>,
    /// buildkitd's image, by digest.
    #[serde(default)]
    pub buildkit_image: Option<String>,
}

/// The images a node build runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Images {
    /// The client image; none: this installation does not build on nodes.
    pub client: Option<String>,
    /// buildkitd's image.
    pub buildkit: String,
}

impl Images {
    /// The images of `settings`, the environment's (`ONE_BUILDER_IMAGE`, `ONE_BUILDKIT_IMAGE`)
    /// first.
    ///
    /// # Errors
    /// An image that is not pinned by digest.
    pub fn of(
        settings: &Settings,
        builder_env: Option<String>,
        buildkit_env: Option<String>,
    ) -> Result<Self, String> {
        let client = builder_env
            .filter(|v| !v.is_empty())
            .or_else(|| settings.client_image.clone());
        let buildkit = buildkit_env
            .filter(|v| !v.is_empty())
            .or_else(|| settings.buildkit_image.clone())
            .unwrap_or_else(|| BUILDKIT_IMAGE.to_owned());
        for image in client.iter().chain(std::iter::once(&buildkit)) {
            if !node::pinned(image) {
                return Err(format!(
                    "`{image}` is not pinned by digest (`…@sha256:<hex>`)"
                ));
            }
        }
        Ok(Self { client, buildkit })
    }
}

/// A build's job, waiting for its node to ask for it.
struct Lease {
    token: String,
    target: String,
    job: BuildJob,
    until: Instant,
}

/// The jobs started builds wait with, by build id, in this process's memory only (One's builds
/// already keep their redactors there): a restart of One before the node asks makes the node's
/// start fail, and the build program starts the build again.
#[derive(Default)]
pub struct Jobs {
    leases: Mutex<BTreeMap<String, Lease>>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jobs")
            .field("waiting", &self.leases().len())
            .finish()
    }
}

impl Jobs {
    fn leases(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Lease>> {
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `job` for the node behind `target`; the lease to ask with.
    fn put(&self, job: BuildJob, target: &str) -> String {
        let token = format!(
            "{}{}",
            ulid::Ulid::new().to_string().to_lowercase(),
            ulid::Ulid::new().to_string().to_lowercase()
        );
        let mut leases = self.leases();
        leases.retain(|_, l| l.until > Instant::now());
        leases.insert(
            job.build_id.clone(),
            Lease {
                token: token.clone(),
                target: target.to_owned(),
                job,
                until: Instant::now() + Duration::from_secs(node::LEASE_TTL_SECS),
            },
        );
        token
    }

    /// Forgets the job of `build`: it has started, or ended.
    fn drop_job(&self, build: &str) {
        self.leases().remove(build);
    }

    /// The job `ask` names, when its lease holds: the target it must be asked from, and the job.
    fn take(&self, ask: &JobAsk) -> Option<(String, BuildJob)> {
        let leases = self.leases();
        let lease = leases.get(&ask.build_id)?;
        (lease.token == ask.lease && lease.until > Instant::now())
            .then(|| (lease.target.clone(), lease.job.clone()))
    }
}

/// The `build.job` ask: a node's build's job, for the build's lease, to the server it was placed
/// on only.
#[derive(Debug, Clone)]
pub struct JobAsks {
    jobs: Arc<Jobs>,
    targets: TargetDirectory,
}

#[async_trait]
impl ever_one_node_proto::AskHandler for JobAsks {
    async fn answer(&self, server: &str, payload: &Value) -> ever_one_node_proto::Outcome {
        use ever_one_node_proto::{ErrorCode, Outcome};
        let Ok(ask) = serde_json::from_value::<JobAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "a `build.job` names a build and its lease",
            );
        };
        let Some((target, job)) = self.jobs.take(&ask) else {
            return Outcome::error(
                ErrorCode::NOT_FOUND,
                format!("no job waits for {} with this lease", ask.build_id),
            );
        };
        let here = match self.targets.resolve(&target).await {
            Ok(Some(row)) => row.config.get("server_id").and_then(Value::as_str) == Some(server),
            Ok(None) => false,
            Err(e) => return Outcome::error(ErrorCode::FAILED, e.to_string()),
        };
        if !here {
            return Outcome::error(
                ErrorCode::FORBIDDEN,
                format!("{} was not placed on this server", ask.build_id),
            );
        }
        match serde_json::to_value(JobAnswer { job }) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

/// The `node` executor.
#[derive(Debug, Clone)]
pub struct NodeExecutor {
    targets: TargetDirectory,
    images: Images,
    jobs: Arc<Jobs>,
}

impl NodeExecutor {
    /// An executor over `targets`' links, running `images`.
    #[must_use]
    pub fn new(targets: TargetDirectory, images: Images) -> Self {
        Self {
            targets,
            images,
            jobs: Arc::new(Jobs::default()),
        }
    }

    /// The `build.job` ask's handler, sharing this executor's waiting jobs.
    #[must_use]
    pub fn job_asks(&self) -> JobAsks {
        JobAsks {
            jobs: self.jobs.clone(),
            targets: self.targets.clone(),
        }
    }

    async fn link(&self, builder: Option<&str>) -> Result<(String, AgentLink), ExecutorError> {
        let Some(target) = builder else {
            return Err(ExecutorError::Invalid(
                "a node build names the node it runs on".into(),
            ));
        };
        match self.targets.link(target).await {
            Ok(Some(link)) if link.connected() => Ok((target.to_owned(), link)),
            Ok(_) => Err(ExecutorError::Unavailable(format!(
                "the agent of {target} is not linked"
            ))),
            Err(e) => Err(ExecutorError::Unavailable(e.to_string())),
        }
    }

    fn buildkit(&self) -> Buildkit {
        Buildkit {
            image: self.images.buildkit.clone(),
        }
    }

    async fn call(
        link: &AgentLink,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
    ) -> Result<Value, ExecutorError> {
        link.call_for(command, payload, key, &CallContext::new())
            .await
            .map_err(agent_error)
    }
}

/// A fresh key, for a command that only reads (an agent answers a key it has seen with its first
/// answer).
fn read_key(build: &str, what: &str) -> IdempotencyKey {
    IdempotencyKey::derived(&format!(
        "{build}:{what}:{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
}

/// What the agent's or the link's refusal means to the build program.
#[must_use]
pub fn agent_error(e: AgentCallError) -> ExecutorError {
    match e {
        AgentCallError::Refused { code, message } => match code.as_str() {
            "busy" => ExecutorError::Busy(message),
            "not_found" => ExecutorError::NotFound(message),
            "invalid" => ExecutorError::Invalid(message),
            "unsupported" => ExecutorError::Unsupported(message),
            _ => ExecutorError::Failed(format!("{code}: {message}")),
        },
        AgentCallError::Target(TargetError::Unsupported(_)) => ExecutorError::Unsupported(
            "this node's agent does not build (it is older, or has no container engine)".into(),
        ),
        AgentCallError::Target(TargetError::Invalid(m)) => ExecutorError::Invalid(m),
        AgentCallError::Target(e) => ExecutorError::Unavailable(e.to_string()),
        AgentCallError::Unconfirmed(m) => ExecutorError::Unavailable(m),
    }
}

/// The architecture in the scheduler's words (`amd64`, `arm64`).
fn platform_arch(arch: &str) -> String {
    match arch {
        "x86_64" | "x64" => "amd64".into(),
        "aarch64" => "arm64".into(),
        other => other.into(),
    }
}

/// What `row` offers as a builder, when its agent reports it can build.
#[must_use]
pub fn builder_of(row: &TargetRow) -> Option<BuilderInfo> {
    let build = row.capabilities.build.as_ref()?;
    let (role, value) = node::BUILDER_LABEL;
    let builder_node = row.labels.get(role).is_some_and(|v| v == value);
    let (untrusted, yes) = node::UNTRUSTED_BUILDS_LABEL;
    Some(BuilderInfo {
        id: row.id.clone(),
        executor: KIND.into(),
        tier: if builder_node {
            BuilderTier::Node
        } else {
            BuilderTier::Target
        },
        arch: build.arch.iter().map(|a| platform_arch(a)).collect(),
        slots: if builder_node { build.slots.max(1) } else { 1 },
        // Only a builder node may be isolated: a target that also serves workloads never is.
        isolated: builder_node && row.labels.get(untrusted).is_some_and(|v| v == yes),
    })
}

#[async_trait]
impl BuildExecutor for NodeExecutor {
    fn kind(&self) -> &str {
        KIND
    }

    async fn start(
        &self,
        job: BuildJob,
        on: &Assignment,
        key: &str,
    ) -> Result<BuildHandle, ExecutorError> {
        job.validate()?;
        let Some(client_image) = self.images.client.clone() else {
            return Err(ExecutorError::Unsupported(
                "this installation has no builder image for servers".into(),
            ));
        };
        let (target, link) = self.link(on.builder.as_deref()).await?;
        let build = job.build_id.clone();
        let (workspace, timeout_secs) = (job.workspace, job.limits.timeout_secs);
        let payload = RunBuild {
            build_id: build.clone(),
            workspace,
            timeout_secs,
            lease: self.jobs.put(job, &target),
            client_image,
            buildkit: self.buildkit(),
            capped: on.target_fallback,
        };
        let payload =
            serde_json::to_value(payload).map_err(|e| ExecutorError::Failed(e.to_string()))?;
        let answer = match Self::call(&link, node::RUN, payload, IdempotencyKey::derived(key)).await
        {
            Ok(answer) => answer,
            Err(e) => {
                self.jobs.drop_job(&build);
                return Err(e);
            }
        };
        let started: Started = serde_json::from_value(answer)
            .map_err(|e| ExecutorError::Failed(format!("the node's answer: {e}")))?;
        Ok(BuildHandle {
            executor: KIND.into(),
            id: started.build_id,
            builder: Some(target),
        })
    }

    async fn events(&self, build: &BuildHandle, after: u64) -> Result<EventPage, ExecutorError> {
        let (_, link) = self.link(build.builder.as_deref()).await?;
        let ask = EventsAsk {
            build_id: build.id.clone(),
            after,
        };
        let payload =
            serde_json::to_value(ask).map_err(|e| ExecutorError::Failed(e.to_string()))?;
        let answer =
            Self::call(&link, node::EVENTS, payload, read_key(&build.id, "events")).await?;
        let page: EventPage = serde_json::from_value(answer)
            .map_err(|e| ExecutorError::Failed(format!("the node's events: {e}")))?;
        // The client has run: the node has the job, and One forgets it.
        if !page.events.is_empty() || page.finished.is_some() {
            self.jobs.drop_job(&build.id);
        }
        Ok(page)
    }

    async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError> {
        self.jobs.drop_job(&build.id);
        let (_, link) = self.link(build.builder.as_deref()).await?;
        let payload = serde_json::to_value(BuildRef {
            build_id: build.id.clone(),
        })
        .map_err(|e| ExecutorError::Failed(e.to_string()))?;
        Self::call(&link, node::CANCEL, payload, read_key(&build.id, "cancel"))
            .await
            .map(|_| ())
    }

    async fn prune_cache(&self, scope: &PruneScope) -> Result<PruneReport, ExecutorError> {
        let workspace = match scope {
            PruneScope::Workspace { workspace } | PruneScope::Resource { workspace, .. } => {
                *workspace
            }
            PruneScope::Policy => {
                return Err(ExecutorError::Unsupported(
                    "a policy prune runs on each node by itself (buildkitd's own collection)"
                        .into(),
                ));
            }
        };
        let Some(client_image) = self.images.client.clone() else {
            return Err(ExecutorError::Unsupported(
                "this installation has no builder image for servers".into(),
            ));
        };
        let mut freed = 0_u64;
        for b in self.builders(workspace).await? {
            let (_, link) = self.link(Some(&b.id)).await?;
            let ask = PruneAsk {
                scope: scope.clone(),
                client_image: client_image.clone(),
                buildkit: self.buildkit(),
            };
            let payload =
                serde_json::to_value(ask).map_err(|e| ExecutorError::Failed(e.to_string()))?;
            let answer = Self::call(&link, node::PRUNE, payload, read_key(&b.id, "prune")).await?;
            let report: PruneReport = serde_json::from_value(answer).unwrap_or_default();
            freed = freed.saturating_add(report.freed_bytes);
        }
        Ok(PruneReport { freed_bytes: freed })
    }

    async fn builders(&self, workspace: WorkspaceId) -> Result<Vec<BuilderInfo>, ExecutorError> {
        if self.images.client.is_none() {
            return Ok(Vec::new());
        }
        let listed = self
            .targets
            .list(workspace, Some(TargetKind::Node))
            .await
            .map_err(|e| ExecutorError::Unavailable(e.to_string()))?;
        Ok(listed
            .iter()
            .filter(|t| t.linked)
            .filter_map(|t| builder_of(&t.row))
            .collect())
    }
}

/// The plugin: registers the [`NodeExecutor`] into the [`BuildExecutors`] slot.
#[derive(Debug, Default)]
pub struct BuilderNodePlugin;

impl BuilderNodePlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

fn images(config: &Value) -> PluginResult<Images> {
    let settings = settings(config)?;
    Images::of(
        &settings,
        ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BUILDER_IMAGE").ok(),
        ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BUILDKIT_IMAGE").ok(),
    )
    .map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for BuilderNodePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        images(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let images = images(cx.config())?;
        let r = cx.resources();
        let (Some(executors), Some(targets)) =
            (r.get::<BuildExecutors>(), r.get::<TargetDirectory>())
        else {
            tracing::info!("builder-node: no build or target slot; builds on servers are off");
            return Ok(());
        };
        if images.client.is_none() {
            tracing::info!(
                "builder-node: no builder image (ONE_BUILDER_IMAGE): no server builds yet"
            );
        }
        let executor = NodeExecutor::new(targets, images);
        if let Some(asks) = r.get::<ever_one_node_proto::NodeAsks>() {
            asks.add(node::JOB, Arc::new(executor.job_asks()));
        } else {
            tracing::info!("builder-node: no node link; builds on servers are off");
        }
        executors.register(Arc::new(executor));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests;
