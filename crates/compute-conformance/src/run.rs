//! The driver the scenarios share: a caller that behaves as the rollout program does.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::{ImageRef, Workload};
use ever_one_deploy_api::workload_target::{
    Applied, Capabilities, IdempotencyKey, Observed, Plan, Subject, TargetCx, TargetError,
    TargetRow, WorkloadTarget, conformance,
};
use serde_json::json;

use crate::{Harness, Images, Patience};

/// One scenario's view of the adapter and its target.
pub struct Run<'a> {
    harness: &'a dyn Harness,
    adapter: Arc<dyn WorkloadTarget>,
    target: TargetRow,
    capabilities: Capabilities,
    cx: TargetCx,
    patience: Patience,
    workspace: WorkspaceId,
    id: String,
    keys: AtomicU64,
}

impl std::fmt::Debug for Run<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("target", &self.target.id)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<'a> Run<'a> {
    pub(crate) fn new(harness: &'a dyn Harness, target: TargetRow) -> Self {
        let adapter = harness.adapter();
        let capabilities = adapter.capabilities(&target);
        Self {
            harness,
            adapter,
            capabilities,
            target,
            cx: TargetCx::new(),
            patience: harness.patience(),
            workspace: WorkspaceId::new(),
            id: ulid::Ulid::new().to_string().to_lowercase(),
            keys: AtomicU64::new(0),
        }
    }

    /// The adapter under test.
    #[must_use]
    pub fn adapter(&self) -> &dyn WorkloadTarget {
        self.adapter.as_ref()
    }

    /// The target of this run.
    #[must_use]
    pub const fn target(&self) -> &TargetRow {
        &self.target
    }

    /// What the target claims.
    #[must_use]
    pub const fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The context every call is made with.
    #[must_use]
    pub const fn cx(&self) -> &TargetCx {
        &self.cx
    }

    /// The harness's two images.
    #[must_use]
    pub fn images(&self) -> Images {
        self.harness.images()
    }

    /// How long this run waits.
    #[must_use]
    pub const fn patience(&self) -> Patience {
        self.patience
    }

    /// A workload of this run, apart from every other run's.
    #[must_use]
    pub fn subject(&self, name: &str) -> Subject {
        Subject::new(
            self.workspace,
            format!("prj_{}", self.id),
            format!("env_{}", self.id),
            format!("res_{}{name}", self.id),
        )
    }

    /// A key no other call of the suite uses.
    #[must_use]
    pub fn key(&self, what: &str) -> IdempotencyKey {
        let n = self.keys.fetch_add(1, Ordering::Relaxed);
        IdempotencyKey::derived(&format!("conformance:{}:{what}:{n}", self.id))
    }

    /// The changes the target has made so far, when the harness counts them.
    pub async fn writes(&self) -> Option<u64> {
        self.harness.writes(&self.target).await
    }

    /// Cuts the target off, or connects it again.
    ///
    /// # Errors
    /// The harness's.
    pub async fn set_reachable(&self, reachable: bool) -> Result<(), String> {
        self.harness.set_reachable(&self.target, reachable).await
    }

    /// Calls until the target answers: a transient failure is retried, an unreachable target is
    /// waited for. Anything else, or running out of patience, is the scenario's failure.
    ///
    /// # Errors
    /// What the call kept answering.
    pub async fn retry<T, F, Fut>(&self, what: &str, mut call: F) -> Result<T, String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, TargetError>>,
    {
        let mut last = String::new();
        for _ in 0..self.patience.attempts {
            match call().await {
                Ok(value) => return Ok(value),
                Err(e) if e.may_pass() => last = e.to_string(),
                Err(e) => return Err(format!("{what}: {e}")),
            }
            tokio::time::sleep(self.patience.pause).await;
        }
        Err(format!(
            "{what}: still failing after {} attempts ({last})",
            self.patience.attempts
        ))
    }

    /// Calls until the target refuses for good, and returns that refusal: a transient failure and
    /// an unreachable target are waited out, as in [`Run::retry`].
    ///
    /// # Errors
    /// When the call is accepted, or keeps failing in a way that may pass.
    pub async fn refusal<T, F, Fut>(&self, what: &str, mut call: F) -> Result<TargetError, String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, TargetError>>,
    {
        for _ in 0..self.patience.attempts {
            match call().await {
                Ok(_) => return Err(format!("{what} was accepted")),
                Err(e) if e.may_pass() => {}
                Err(e) => return Ok(e),
            }
            tokio::time::sleep(self.patience.pause).await;
        }
        Err(format!(
            "{what}: no lasting answer after {} attempts",
            self.patience.attempts
        ))
    }

    /// Observes `subject`.
    ///
    /// # Errors
    /// See [`Run::retry`].
    pub async fn observe(&self, subject: &Subject) -> Result<Observed, String> {
        self.retry("observe", || {
            self.adapter.observe(&self.cx, &self.target, subject)
        })
        .await
    }

    /// Plans `desired` against a fresh observation.
    ///
    /// # Errors
    /// See [`Run::retry`].
    pub async fn plan(&self, subject: &Subject, desired: &Workload) -> Result<Plan, String> {
        let observed = self.observe(subject).await?;
        self.retry("plan", || {
            self.adapter
                .plan(&self.cx, &self.target, desired, &observed)
        })
        .await
    }

    /// Applies `plan` under `key`, retrying with the same key.
    ///
    /// # Errors
    /// See [`Run::retry`].
    pub async fn apply(&self, plan: &Plan, key: &IdempotencyKey) -> Result<Applied, String> {
        self.retry("apply", || {
            self.adapter
                .apply(&self.cx, &self.target, plan, key.clone())
        })
        .await
    }

    /// Destroys `subject` under `key`, retrying with the same key.
    ///
    /// # Errors
    /// See [`Run::retry`].
    pub async fn destroy(&self, subject: &Subject, key: &IdempotencyKey) -> Result<(), String> {
        self.retry("destroy", || {
            self.adapter
                .destroy(&self.cx, &self.target, subject, key.clone())
        })
        .await
    }

    /// Observes until `done` holds.
    ///
    /// # Errors
    /// The last observation, when patience runs out.
    pub async fn wait_for(
        &self,
        subject: &Subject,
        what: &str,
        done: impl Fn(&Observed) -> bool,
    ) -> Result<Observed, String> {
        let mut last = None;
        for _ in 0..self.patience.attempts {
            let observed = self.observe(subject).await?;
            if done(&observed) {
                return Ok(observed);
            }
            last = Some(observed);
            tokio::time::sleep(self.patience.pause).await;
        }
        Err(format!(
            "{what}: not reached after {} observations; last: {}",
            self.patience.attempts,
            last.map_or_else(|| "nothing".to_owned(), |o| brief(&o))
        ))
    }

    /// Plans, applies and waits until the target runs exactly `desired`, all of it ready: one
    /// rollout.
    ///
    /// # Errors
    /// Whatever stopped it.
    pub async fn converge(
        &self,
        subject: &Subject,
        desired: &Workload,
    ) -> Result<Observed, String> {
        let plan = self.plan(subject, desired).await?;
        self.apply(&plan, &self.key("apply")).await?;
        self.wait_for(subject, "the workload converges", |o| o.converged(desired))
            .await
    }

    /// The adapter's volume verbs, when the harness gives them.
    #[must_use]
    pub fn volumes(&self) -> Option<Arc<dyn ever_one_deploy_api::volume_target::VolumeTarget>> {
        self.harness.volumes()
    }

    /// Writes a file inside a running replica of `process` (the harness's [`Harness::write_file`]).
    ///
    /// # Errors
    /// The harness's.
    pub async fn write_file(
        &self,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        self.harness
            .write_file(&self.target, subject, process, path, content)
            .await
    }

    /// Reads a file inside a running replica of `process` (the harness's [`Harness::read_file`]).
    ///
    /// # Errors
    /// The harness's.
    pub async fn read_file(
        &self,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        self.harness
            .read_file(&self.target, subject, process, path)
            .await
    }

    /// Removes a scenario's workload when it is done (best effort: the scenario's own result
    /// stands).
    pub async fn clean_up(&self, subject: &Subject) {
        let _ = self.destroy(subject, &self.key("cleanup")).await;
    }
}

/// One line about an observation, for a failure message.
pub(crate) fn brief(observed: &Observed) -> String {
    if observed.processes.is_empty() {
        return "no process".to_owned();
    }
    observed
        .processes
        .iter()
        .map(|p| {
            format!(
                "{} {:?} {}/{} ready, {} restart(s), image {}",
                p.name,
                p.state,
                p.ready_replicas,
                p.desired_replicas,
                p.restarts,
                p.image_digest.as_deref().unwrap_or("?")
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The suite's workload: one process `web` of the conformance image with a readiness probe, a
/// behaviour and one setting (changing the setting is a configuration-only update).
pub(crate) fn workload(image: &ImageRef, replicas: u32, behavior: &str, setting: &str) -> Workload {
    serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": image.registry,
                "repository": image.repository,
                "digest": image.digest,
            },
            "env": [
                { "name": conformance::BEHAVIOR_ENV, "value": behavior },
                { "name": conformance::SETTING_ENV, "value": setting },
            ],
            "ports": [{ "name": "http", "port": 8080 }],
            "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } },
            "replicas": replicas,
        }],
    }))
    .unwrap_or_else(|_| Workload::empty())
}

/// The suite's whole workload: `web` as in [`workload`], a second process `worker`, a route to
/// `web` where the target carries HTTP, and a volume mounted in `worker` where the target has
/// volumes. Two processes also make a crash halfway through an apply leave one of them behind.
pub(crate) fn whole(run: &Run<'_>, image: &ImageRef, setting: &str) -> Workload {
    let mut all = workload(image, 1, conformance::HEALTHY, setting);
    let capabilities = run.capabilities();
    let volumes = capabilities.volumes.any();
    let worker = json!({
        "name": "worker",
        "image": {
            "registry": image.registry,
            "repository": image.repository,
            "digest": image.digest,
        },
        "env": [{ "name": conformance::BEHAVIOR_ENV, "value": conformance::HEALTHY }],
        "mounts": if volumes { json!([{ "volume": "data", "path": "/data" }]) } else { json!([]) },
    });
    if let Ok(worker) = serde_json::from_value(worker) {
        all.processes.push(worker);
    }
    if capabilities.protocols.http
        && let Ok(route) =
            serde_json::from_value(json!({ "name": "web", "process": "web", "port": "http" }))
    {
        all.routes.push(route);
    }
    if volumes && let Ok(volume) = serde_json::from_value(json!({ "name": "data", "size_mib": 64 }))
    {
        all.volumes.push(volume);
    }
    all
}

/// The healthy workload at `image` with one replica.
pub(crate) fn healthy(image: &ImageRef) -> Workload {
    workload(image, 1, conformance::HEALTHY, "a")
}
