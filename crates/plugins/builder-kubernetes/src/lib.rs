//! `builder-kubernetes` — builds on attached Kubernetes clusters (spec 032 / H11 decision 6).
//!
//! The `kubernetes` [`BuildExecutor`]: a build runs as one pod in namespace `ever-builds` of a
//! cluster the workspace attached (H07) and **marked for builds**: its target carries the label
//! `ever.role=builder` (as builder nodes do) and runs Kubernetes 1.29 or later (the pod's
//! `BuildKit` is a native sidecar). The pod is rootless `BuildKit` beside `ever-one build-step`
//! ([`pod`]); its job waits in a Secret the pod owns. The cluster is reached through the
//! `kubernetes` plugin's [`AttachedClusters`] slot, so this plugin never sees its credential.
//!
//! - `start` creates the pod, then its Secret; a pod that exists already is the same build
//!   started again (its key is the build id).
//! - `events` reads the step's log: each line one event (its JSON) or a log line, numbered from 1,
//!   so a cursor is a line number. The outcome is the step's last event; a pod that ended without
//!   one failed on the builder (or timed out, past its deadline).
//! - `cancel` deletes the pod (and with it the Secret). An ended pod stays for its events to be
//!   read; each `start` removes the ones older than [`KEEP_ENDED`] (a pod is not a Job, so no
//!   `ttlSecondsAfterFinished`).
//! - The cache is remote only (the registry's), so `prune_cache` has nothing to free here.
//!
//! The cluster's access is the published one (`kubernetes` plugin's RBAC YAML: the namespace
//! `ever-builds`, Ever One's workloads role bound there, and the build's right to create pods).
//! A build needs the client image (`ever-one-builder`) by digest: `ONE_BUILDER_IMAGE`, or the
//! `client_image` setting; until one is set, the executor offers no builder.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod pod;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_build_api::node::{self, client_line};
use ever_one_build_api::{
    Assignment, BuildEvent, BuildExecutor, BuildExecutors, BuildHandle, BuildJob, BuilderInfo,
    BuilderTier, EventPage, ExecutorError, FailureReason, LogStream, Outcome, PruneReport,
    PruneScope, Sequenced,
};
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetHealth, TargetKind, TargetRow};
use ever_one_k8s_apply::attached::{AttachedClusters, BUILDS_NAMESPACE};
use ever_one_k8s_apply::{Body, Client};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("builder-kubernetes"),
    name: "Builds on Kubernetes",
    version: "0.1.0",
    description: "Run builds as pods on Kubernetes clusters you attached and marked for builds: rootless BuildKit beside the build step, one pod per build.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_BUILDER_IMAGE", "ONE_BUILDKIT_ROOTLESS_IMAGE"],
    storage: &[],
};

/// The executor kind.
pub const KIND: &str = "kubernetes";

/// `BuildKit` v0.27.1 rootless (Apache-2.0), the multi-architecture index, by digest.
pub const BUILDKIT_ROOTLESS_IMAGE: &str = "moby/buildkit:v0.27.1-rootless@sha256:5616ed4e78a3552f3575864c8ab585c882b892c4e93b6a7b6ac8afbc98bd2f7a";

/// The oldest Kubernetes minor version that takes builds (native sidecars, 1.29).
pub const MIN_MINOR: u32 = 29;

/// How many builds a cluster runs at once when the settings say nothing.
pub const DEFAULT_SLOTS: u32 = 4;

/// How long after its creation an ended build's pod is kept for its events: longer than the
/// longest build (two hours) and the hour its events are read after.
pub const KEEP_ENDED: time::Duration = time::Duration::hours(3);

/// The grace a canceled build's pod gets to stop, in seconds.
pub const CANCEL_GRACE_S: u32 = 5;

/// The longest step log read (bytes): a build's log beyond it is cut.
pub const LOG_MAX: u64 = 16 * 1024 * 1024;

/// The plugin's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The client image (`ever-one-builder`), by digest.
    #[serde(default)]
    pub client_image: Option<String>,
    /// Rootless `BuildKit`'s image, by digest.
    #[serde(default)]
    pub buildkit_image: Option<String>,
    /// How many builds one cluster runs at once ([`DEFAULT_SLOTS`]).
    #[serde(default)]
    pub slots: Option<u32>,
}

/// The images a cluster build runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Images {
    /// The client image; none: this installation does not build on clusters.
    pub client: Option<String>,
    /// Rootless `BuildKit`'s image.
    pub buildkit: String,
}

impl Images {
    /// The images of `settings`, the environment's (`ONE_BUILDER_IMAGE`,
    /// `ONE_BUILDKIT_ROOTLESS_IMAGE`) first.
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
            .unwrap_or_else(|| BUILDKIT_ROOTLESS_IMAGE.to_owned());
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

/// The minor version of a `v1.31.2`-style Kubernetes version.
fn minor(version: &str) -> Option<u32> {
    version
        .trim_start_matches('v')
        .split('.')
        .nth(1)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// The architecture in the scheduler's words (`amd64`, `arm64`).
fn platform_arch(arch: &str) -> String {
    match arch {
        "x86_64" | "x64" => "amd64".into(),
        "aarch64" => "arm64".into(),
        other => other.into(),
    }
}

/// What `row` offers as a builder: an attached cluster marked for builds (`ever.role=builder`),
/// reachable, on Kubernetes 1.29 or later.
#[must_use]
pub fn builder_of(row: &TargetRow, slots: u32) -> Option<BuilderInfo> {
    let (role, builder) = node::BUILDER_LABEL;
    if row.kind != TargetKind::Kubernetes
        || row.labels.get(role).is_none_or(|v| v != builder)
        || row.health == TargetHealth::Unreachable
        || row
            .capabilities
            .kubernetes_version
            .as_deref()
            .and_then(minor)
            .is_none_or(|m| m < MIN_MINOR)
    {
        return None;
    }
    let (untrusted, yes) = node::UNTRUSTED_BUILDS_LABEL;
    Some(BuilderInfo {
        id: row.id.clone(),
        executor: KIND.into(),
        tier: BuilderTier::Cluster,
        arch: row
            .capabilities
            .arch
            .iter()
            .map(|a| platform_arch(a))
            .collect(),
        slots: slots.max(1),
        isolated: row.labels.get(untrusted).is_some_and(|v| v == yes),
    })
}

/// The `kubernetes` executor.
#[derive(Debug)]
pub struct KubeExecutor {
    targets: TargetDirectory,
    clusters: AttachedClusters,
    images: Images,
    slots: u32,
    /// Builds canceled by this process: their pod's absence reads as canceled, not lost.
    canceled: Mutex<BTreeSet<String>>,
}

/// A cluster's refusal, typed for the build program.
fn refused(doing: &str, status: StatusCode, body: &Value) -> ExecutorError {
    let why = body["message"].as_str().unwrap_or_default();
    let said = if why.is_empty() {
        status.to_string()
    } else {
        format!("{status}: {why}")
    };
    match status {
        StatusCode::FORBIDDEN => ExecutorError::Unavailable(format!(
            "the cluster refused {doing} ({said}); apply the published access again, which grants builds in `{BUILDS_NAMESPACE}`"
        )),
        StatusCode::NOT_FOUND => ExecutorError::NotFound(format!("{doing}: {said}")),
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST => {
            ExecutorError::Invalid(format!("{doing}: {said}"))
        }
        s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
            ExecutorError::Unavailable(format!("{doing}: {said}"))
        }
        _ => ExecutorError::Failed(format!("{doing}: {said}")),
    }
}

fn unreachable(e: impl std::fmt::Display) -> ExecutorError {
    ExecutorError::Unavailable(format!("the cluster is unreachable: {e}"))
}

impl KubeExecutor {
    /// An executor over `targets`, reaching clusters through `clusters`, running `images`.
    #[must_use]
    pub fn new(
        targets: TargetDirectory,
        clusters: AttachedClusters,
        images: Images,
        slots: u32,
    ) -> Self {
        Self {
            targets,
            clusters,
            images,
            slots,
            canceled: Mutex::new(BTreeSet::new()),
        }
    }

    fn canceled(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.canceled.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn client(&self, builder: Option<&str>) -> Result<Client, ExecutorError> {
        let target = builder.ok_or_else(|| {
            ExecutorError::Invalid("a cluster build names the cluster it runs on".into())
        })?;
        self.clusters
            .client(target)
            .await
            .map_err(ExecutorError::Unavailable)
    }

    fn path(kind: &str, name: Option<&str>) -> String {
        let base = format!("/api/v1/namespaces/{BUILDS_NAMESPACE}/{kind}");
        name.map_or(base.clone(), |n| format!("{base}/{n}"))
    }

    /// The pod's uid: the one just created, or the one already there (the same build).
    async fn create_pod(&self, client: &Client, object: &Value) -> Result<String, ExecutorError> {
        let answer = client
            .call(Method::POST, &Self::path("pods", None), Body::Json(object))
            .await
            .map_err(unreachable)?;
        let body = answer.json();
        if answer.status.is_success() {
            return Ok(body["metadata"]["uid"].as_str().unwrap_or_default().into());
        }
        if answer.status != StatusCode::CONFLICT {
            return Err(refused("creating the build's pod", answer.status, &body));
        }
        let name = object["metadata"]["name"].as_str().unwrap_or_default();
        let existing = client
            .call(Method::GET, &Self::path("pods", Some(name)), Body::None)
            .await
            .map_err(unreachable)?;
        if !existing.status.is_success() {
            return Err(refused(
                "reading the build's pod",
                existing.status,
                &existing.json(),
            ));
        }
        Ok(existing.json()["metadata"]["uid"]
            .as_str()
            .unwrap_or_default()
            .into())
    }

    /// Removes the build pods that ended and are older than [`KEEP_ENDED`] (their Secrets go with
    /// them). Best effort: a cluster that refuses leaves them for the next start.
    async fn sweep(&self, client: &Client) {
        let Ok(listed) = client
            .list(
                &Self::path("pods", None),
                &format!("labelSelector={}", pod::LABEL_BUILD),
                500,
            )
            .await
        else {
            return;
        };
        let now = time::OffsetDateTime::now_utc();
        for item in listed.items {
            let phase = item["status"]["phase"].as_str().unwrap_or_default();
            let old = item["metadata"]["creationTimestamp"]
                .as_str()
                .and_then(|t| {
                    time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                        .ok()
                })
                .is_some_and(|created| now - created > KEEP_ENDED);
            if (phase == "Succeeded" || phase == "Failed")
                && old
                && let Some(name) = item["metadata"]["name"].as_str()
            {
                let _ = client.delete(&Self::path("pods", Some(name))).await;
            }
        }
    }

    /// The step's log, one line each; none while the step has not started.
    async fn log(&self, client: &Client, name: &str) -> Result<Vec<String>, ExecutorError> {
        let path = format!(
            "{}/log?container={}&limitBytes={LOG_MAX}",
            Self::path("pods", Some(name)),
            pod::STEP
        );
        let answer = client
            .call(Method::GET, &path, Body::None)
            .await
            .map_err(unreachable)?;
        if answer.status == StatusCode::BAD_REQUEST {
            // "container \"step\" … is waiting to start": nothing printed yet.
            return Ok(Vec::new());
        }
        if !answer.status.is_success() {
            return Err(refused(
                "reading the build's log",
                answer.status,
                &answer.json(),
            ));
        }
        Ok(answer.text().lines().map(str::to_owned).collect())
    }
}

/// The outcome of a pod that ended without the step's: past its deadline, or the builder's
/// fault.
fn ended_without_outcome(pod: &Value) -> Option<Outcome> {
    let phase = pod["status"]["phase"].as_str().unwrap_or_default();
    if phase != "Failed" && phase != "Succeeded" {
        return None;
    }
    if pod["status"]["reason"].as_str() == Some("DeadlineExceeded") {
        return Some(Outcome::TimedOut);
    }
    let why = pod["status"]["message"]
        .as_str()
        .or_else(|| pod["status"]["reason"].as_str())
        .unwrap_or("it gave no reason");
    Some(Outcome::Failed {
        reason: FailureReason::Builder,
        message: format!("the build's pod ended without an outcome ({phase}: {why})"),
    })
}

/// The page after `after` of `lines`, ending with `ended` when the step printed no outcome.
fn page(lines: &[String], after: u64, ended: Option<Outcome>) -> EventPage {
    let mut events: Vec<BuildEvent> = lines
        .iter()
        .map(|l| client_line(l, LogStream::Stdout))
        .collect();
    let mut finished = events.iter().rev().find_map(|e| match e {
        BuildEvent::Finished { outcome } => Some(outcome.clone()),
        _ => None,
    });
    if finished.is_none()
        && let Some(outcome) = ended
    {
        events.push(BuildEvent::Finished {
            outcome: outcome.clone(),
        });
        finished = Some(outcome);
    }
    let sequenced: Vec<Sequenced> = events
        .into_iter()
        .zip(1_u64..)
        .filter(|(_, seq)| *seq > after)
        .map(|(event, seq)| Sequenced { seq, event })
        .collect();
    EventPage {
        next: sequenced.last().map_or(after, |s| s.seq),
        events: sequenced,
        finished,
    }
}

#[async_trait]
impl BuildExecutor for KubeExecutor {
    fn kind(&self) -> &str {
        KIND
    }

    async fn start(
        &self,
        job: BuildJob,
        on: &Assignment,
        _key: &str,
    ) -> Result<BuildHandle, ExecutorError> {
        job.validate()?;
        let Some(client_image) = self.images.client.clone() else {
            return Err(ExecutorError::Unsupported(
                "this installation has no builder image for clusters".into(),
            ));
        };
        let client = self.client(on.builder.as_deref()).await?;
        self.sweep(&client).await;
        let object = pod::pod(&job, BUILDS_NAMESPACE, &client_image, &self.images.buildkit);
        let uid = self.create_pod(&client, &object).await?;
        let secret = pod::secret(&job, BUILDS_NAMESPACE, &uid).map_err(ExecutorError::Failed)?;
        let answer = client
            .call(
                Method::POST,
                &Self::path("secrets", None),
                Body::Json(&secret),
            )
            .await
            .map_err(unreachable)?;
        if !answer.status.is_success() && answer.status != StatusCode::CONFLICT {
            return Err(refused(
                "creating the build's job",
                answer.status,
                &answer.json(),
            ));
        }
        Ok(BuildHandle {
            executor: KIND.into(),
            id: job.build_id,
            builder: on.builder.clone(),
        })
    }

    async fn events(&self, build: &BuildHandle, after: u64) -> Result<EventPage, ExecutorError> {
        // A build on no cluster is no build this executor knows.
        let Some(builder) = build.builder.as_deref() else {
            return Err(ExecutorError::NotFound(format!(
                "{} runs on no cluster",
                build.id
            )));
        };
        let client = self.client(Some(builder)).await?;
        let name = pod::name(&build.id);
        let answer = client
            .call(Method::GET, &Self::path("pods", Some(&name)), Body::None)
            .await
            .map_err(unreachable)?;
        if answer.status == StatusCode::NOT_FOUND {
            // Canceled here: its pod went with the cancel. Otherwise the cluster has no such
            // build (never started, or removed behind One's back): the build program fails it.
            if self.canceled().contains(&build.id) {
                return Ok(page(&[], after, Some(Outcome::Canceled)));
            }
            return Err(ExecutorError::NotFound(format!(
                "the cluster has no pod for {}",
                build.id
            )));
        }
        if !answer.status.is_success() {
            return Err(refused(
                "reading the build's pod",
                answer.status,
                &answer.json(),
            ));
        }
        let pod = answer.json();
        let lines = self.log(&client, &name).await?;
        // Canceled here: ended now, while its pod still terminates (an outcome the step printed
        // before the cancel stands).
        if self.canceled().contains(&build.id) {
            return Ok(page(&lines, after, Some(Outcome::Canceled)));
        }
        Ok(page(&lines, after, ended_without_outcome(&pod)))
    }

    async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError> {
        self.canceled().insert(build.id.clone());
        let client = self.client(build.builder.as_deref()).await?;
        let name = pod::name(&build.id);
        // A short grace: the build step has nothing to save, and its slot frees with the pod.
        for kind in ["pods", "secrets"] {
            client
                .delete(&format!(
                    "{}?gracePeriodSeconds={CANCEL_GRACE_S}",
                    Self::path(kind, Some(&name))
                ))
                .await
                .map_err(|e| match e.status() {
                    Some(status) => refused("deleting the build's pod", status, &Value::Null),
                    None => unreachable(e),
                })?;
        }
        Ok(())
    }

    async fn prune_cache(&self, _scope: &PruneScope) -> Result<PruneReport, ExecutorError> {
        // A cluster build keeps no cache of its own: its pod's `BuildKit` goes with the pod, and
        // the cache it reads and writes is the registry's.
        Ok(PruneReport::default())
    }

    async fn builders(&self, workspace: WorkspaceId) -> Result<Vec<BuilderInfo>, ExecutorError> {
        if self.images.client.is_none() {
            return Ok(Vec::new());
        }
        let listed = self
            .targets
            .list(workspace, Some(TargetKind::Kubernetes))
            .await
            .map_err(|e| ExecutorError::Unavailable(e.to_string()))?;
        Ok(listed
            .iter()
            .filter_map(|t| builder_of(&t.row, self.slots))
            .collect())
    }
}

/// The plugin: registers the [`KubeExecutor`] into the [`BuildExecutors`] slot.
#[derive(Debug, Default)]
pub struct BuilderKubernetesPlugin;

impl BuilderKubernetesPlugin {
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

fn images(settings: &Settings) -> PluginResult<Images> {
    Images::of(
        settings,
        ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BUILDER_IMAGE").ok(),
        ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BUILDKIT_ROOTLESS_IMAGE").ok(),
    )
    .map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for BuilderKubernetesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        images(&settings(config)?).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let images = images(&settings)?;
        let r = cx.resources();
        let (Some(executors), Some(targets), Some(clusters)) = (
            r.get::<BuildExecutors>(),
            r.get::<TargetDirectory>(),
            r.get::<AttachedClusters>(),
        ) else {
            tracing::info!(
                "builder-kubernetes: no build, target or cluster slot; builds on clusters are off"
            );
            return Ok(());
        };
        if images.client.is_none() {
            tracing::info!(
                "builder-kubernetes: no builder image (ONE_BUILDER_IMAGE): no cluster builds yet"
            );
        }
        executors.register(Arc::new(KubeExecutor::new(
            targets,
            clusters,
            images,
            settings.slots.unwrap_or(DEFAULT_SLOTS),
        )));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests;
