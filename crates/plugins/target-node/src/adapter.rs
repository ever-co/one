//! The `node` adapter (spec 026 / H05): the [`WorkloadTarget`] verbs over the node agent's
//! link ([`TargetDirectory::link`]).
//!
//! - **One workload at a time.** `apply` sends the node a state **scoped** to the workload
//!   ([`compile::scope`]): every process of it, nothing of the others on the node, which the agent
//!   leaves as they are. `destroy` is the same with no process.
//! - **Generations** follow the send time in microseconds and increase within this process
//!   even when the clock steps back. The agent still refuses earlier generations.
//! - **Once per key.** `apply` is a task on the node, journalled by its key. Before sending, the
//!   adapter asks the node about the key (`task.status`): a key that already succeeded is a
//!   replay and nothing is sent; one still running is waited for; a new one is sent and waited
//!   for (up to [`NodeTarget::with_wait`]; longer is [`TargetError::Transient`], and the same key
//!   asked again goes on waiting). A key that failed for a passing cause (the engine, a pull) is
//!   cleaned on the node and answered `Transient`, so the same key sends again; any other failure
//!   is `Invalid`.
//! - **Observing** asks the node for the workload's scope (`observe`): the processes last
//!   applied and their containers. A replica counts as ready while it runs (probes are not run
//!   yet); one of another definition is the process's `previous`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    AgentLink, Applied, Capabilities, Condition, ExecRequest, ExecSession, ExitInfo,
    ExportArtifacts, IdempotencyKey, LogLine, LogOutput, LogQuery, LogStream, MetricSeries,
    MetricsQuery, Observed, Plan, PlanAction, PreviousDefinition, ProcessObserved, ProcessState,
    Protocols, ROLLOUT_FAILED, RunHandle, RunKind, RunNetwork, RunReason, RunRequest, RunState,
    RunStatus, Subject, TargetCx, TargetDirectory, TargetError, TargetKind, TargetRow,
    VolumeSupport, WorkloadTarget,
};
use ever_one_node_proto::command::{
    APPLY, EDGE_APPLY, IMAGES_PREPULL, LOGS_RANGE, OBSERVE, TASK_CLEAN, TASK_STATUS,
};
use ever_one_node_proto::job::{JOBS_SUSPEND, JobsSuspend};
use ever_one_node_proto::run::{
    RUN_CANCEL, RUN_START, RUN_STATUS, RunAsk, RunEnv, RunReport, RunStart, RunTemplate,
};
use ever_one_node_proto::runtime::{
    LogRange, NodeLogLine, NodeObserved, NodePlan, NodeState, ObservedContainer, PREPULL_MAX,
    Prepull, Restart, by_digest,
};
use ever_one_node_proto::task::{TaskState, TaskStatus};
use serde_json::{Value, json};

use crate::{compile, scopes::Receipt};

pub mod app_gateway;

/// How long `apply` and `destroy` wait for the node by default.
pub const WAIT: Duration = Duration::from_secs(30);

/// The adapter.
#[derive(Debug, Clone)]
pub struct NodeTarget {
    directory: TargetDirectory,
    /// The release store, for each workload's keep set (decision 20).
    releases: Option<ever_one_resources_api::slots::Releases>,
    /// The resources, for each one's rollout policy (its deploy block, decisions 13-16).
    specs: Option<ever_one_resources_api::slots::ResourceSpecs>,
    /// The names each route answers (spec H06: filled by `domains`).
    names: Option<ever_one_edge_api::EdgeNames>,
    /// What was sent of each workload's edge scope (spec H06 decision 16).
    scopes: Option<crate::scopes::Scopes>,
    /// Where secret values live: a route's basic users.
    config: Option<ever_one_secrets_api::config::ConfigResolver>,
    /// The relay's name, which the hosts of nodes without public ingress point at.
    relay_name: Option<String>,
    /// Which jobs One holds suspended (the `jobs` plugin's slot, spec 040 decision 24).
    jobs: Option<ever_one_deploy_api::job_reports::JobReports>,
    wait: Duration,
    poll: Duration,
}

/// A node refused a scope as older than the one it holds (a refresh or a rollout got there
/// first); the edge contract's `Stale`, through the link.
fn stale(e: &TargetError) -> bool {
    matches!(e, TargetError::Invalid(m) if m.contains("stale: generation"))
}

/// How many times a scope is sent again when another send got there first.
const SEND_AGAIN: u32 = 2;

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

// A clock correction between apply and destroy must not reverse their order.
// Only the local controller's recorded refresh state can supply a floor. A
// refusal from the agent never authorizes overwriting a competing writer.
fn generation(floor: u64) -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    issue_generation(&LAST, now_micros(), floor)
}

fn issue_generation(last: &AtomicU64, sample: u64, floor: u64) -> u64 {
    let mut previous = last.load(Ordering::Relaxed);
    loop {
        let next = sample.max(previous.max(floor).saturating_add(1));
        match last.compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(current) => previous = current,
        }
    }
}

#[test]
fn generation_survives_equal_times_clock_steps_and_refreshes() {
    let last = AtomicU64::new(0);
    assert_eq!(issue_generation(&last, 5_000_000, 0), 5_000_000);
    assert_eq!(issue_generation(&last, 5_000_000, 0), 5_000_001);
    assert_eq!(issue_generation(&last, 3_000_000, 0), 5_000_002);
    assert_eq!(issue_generation(&last, 4_000_000, 5_000_008), 5_000_009);
    assert_eq!(issue_generation(&last, 4_000_001, 0), 5_000_010);
    assert_eq!(issue_generation(&last, 6_000_000, 0), 6_000_000);
}

/// A key for a read (`observe`, `task.status`): reads are not journalled, any fresh key does.
/// `request` in `subject` as the node's `run.start` (spec 040). A run gets all of its process's
/// volumes or none (`mounts: []`) on a node; its variables are plain values (its process's own
/// secrets are its template's).
fn run_start(
    subject: &Subject,
    request: RunRequest,
    key: &IdempotencyKey,
) -> Result<RunStart, TargetError> {
    let problems = request.problems();
    if !problems.is_empty() {
        return Err(TargetError::Invalid(problems.join("; ")));
    }
    if request.mounts.as_ref().is_some_and(|m| !m.is_empty()) {
        return Err(TargetError::Invalid(
            "a run on a node gets all of its process's volumes, or none (`mounts: []`)".into(),
        ));
    }
    if request.interactive {
        return Err(TargetError::unsupported("interactive runs on a node"));
    }
    let template = match (&request.process, &request.image) {
        _ if request.host_as.is_some() => {
            RunTemplate::Host(request.host_as.clone().unwrap_or_default())
        }
        (Some(process), _) => RunTemplate::Process(process.clone()),
        (None, Some(image)) => RunTemplate::Image(image.clone()),
        (None, None) => {
            return Err(TargetError::Invalid(
                "a run names a process or an image".into(),
            ));
        }
    };
    let mut env = Vec::new();
    for e in &request.env {
        let Some(value) = &e.value else {
            return Err(TargetError::Invalid(format!(
                "`{}`: a run's own variables are plain values on a node (its process's secrets come with its template)",
                e.name
            )));
        };
        env.push(RunEnv {
            name: e.name.clone(),
            value: Some(value.clone()),
            value_from: None,
        });
    }
    let resources = request.resources.clone().unwrap_or_default();
    Ok(RunStart {
        key: key.as_str().to_owned(),
        kind: match request.kind {
            RunKind::System => "system".into(),
            RunKind::User => "user".into(),
        },
        workspace: subject.workspace.to_string(),
        project: subject.project.clone(),
        environment: subject.environment.clone(),
        resource: subject.key(),
        template,
        command: request.command.clone(),
        env,
        volumes: request.mounts.clone(),
        helper_bin: request.helper_bin,
        scratch_mib: request.scratch_mib,
        no_network: request.network == RunNetwork::None,
        cpu_millis: resources.cpu_millis,
        memory_mib: resources.memory_mib,
        deadline_s: request.deadline_s(),
        labels: request.labels.clone(),
        stdin: request.stdin.map(|s| s.0),
        exec: request.mode == ever_one_deploy_api::workload::JobMode::Exec,
    })
}

/// The node's report as the contract's status.
fn run_status(report: &RunReport) -> RunStatus {
    let state = match report.state.as_str() {
        "pending" => RunState::Pending,
        "running" => RunState::Running,
        "succeeded" => RunState::Succeeded,
        "failed" => RunState::Failed,
        "timed_out" => RunState::TimedOut,
        "canceled" => RunState::Canceled,
        _ => RunState::Unknown,
    };
    let reason = report.reason.as_deref().map(|r| match r {
        "completed" => RunReason::Completed,
        "failed" => RunReason::Failed,
        "oom" => RunReason::Oom,
        "timeout" => RunReason::Timeout,
        "replaced" => RunReason::Replaced,
        "killed" => RunReason::Killed,
        "start_error" => RunReason::StartError,
        _ => RunReason::Other,
    });
    RunStatus {
        state,
        exit_code: report.exit_code,
        reason,
        started_at_ms: report.started_at_ms,
        ended_at_ms: report.ended_at_ms,
        placement: report.container.clone(),
        tail: report.tail.clone().or_else(|| report.error.clone()),
    }
}

fn read_key(what: &str) -> IdempotencyKey {
    IdempotencyKey::derived(&format!("{what}:{}", ulid::Ulid::new()))
}

fn digest(image: &str) -> Option<String> {
    image.split_once('@').map(|(_, d)| d.to_owned())
}

fn running(c: &ObservedContainer) -> bool {
    c.state == "running"
}

/// Running, not being drained and, when the process has a readiness probe, passing it.
fn ready(c: &ObservedContainer) -> bool {
    running(c) && !c.draining && c.ready != Some(false)
}

/// Restarts after which a replica that is not ready is in a crash loop.
const CRASH_LOOP_RESTARTS: u32 = 3;

impl NodeTarget {
    /// The adapter over the targets' agent links.
    #[must_use]
    pub const fn new(directory: TargetDirectory) -> Self {
        Self {
            directory,
            releases: None,
            specs: None,
            names: None,
            scopes: None,
            config: None,
            relay_name: None,
            jobs: None,
            wait: WAIT,
            poll: Duration::from_millis(200),
        }
    }

    /// The same adapter pointing the hosts of nodes without public ingress at `name`, the relay's
    /// (spec 027 / H06 decision 17).
    #[must_use]
    pub fn with_relay_name(mut self, name: &str) -> Self {
        self.relay_name = Some(name.to_owned());
        self
    }

    /// The same adapter taking each workload's keep set from `releases` (decision 20).
    #[must_use]
    pub fn with_releases(mut self, releases: ever_one_resources_api::slots::Releases) -> Self {
        self.releases = Some(releases);
        self
    }

    /// The same adapter reading which jobs are suspended from `jobs` (spec 040 decision 24).
    #[must_use]
    pub fn with_jobs(mut self, jobs: ever_one_deploy_api::job_reports::JobReports) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// The names of `subject`'s suspended jobs: read before an apply's generation is taken, so
    /// a suspension sent after it is newer.
    async fn suspended_jobs(&self, subject: &Subject) -> Result<Vec<String>, TargetError> {
        match &self.jobs {
            None => Ok(Vec::new()),
            Some(jobs) => jobs
                .suspended(&subject.resource)
                .await
                .map_err(|e| TargetError::Transient(format!("the suspended jobs: {e}"))),
        }
    }

    /// The same adapter reading each resource's rollout policy from `specs`.
    #[must_use]
    pub fn with_specs(mut self, specs: ever_one_resources_api::slots::ResourceSpecs) -> Self {
        self.specs = Some(specs);
        self
    }

    /// Names each route's hosts through `names` (the `domains` plugin's slot).
    #[must_use]
    pub fn with_names(mut self, names: ever_one_edge_api::EdgeNames) -> Self {
        self.names = Some(names);
        self
    }

    /// Reads a route's basic users from `config`.
    #[must_use]
    pub fn with_config(mut self, config: ever_one_secrets_api::config::ConfigResolver) -> Self {
        self.config = Some(config);
        self
    }

    /// Keeps what it sends of each workload's edge scope in `scopes`, so that a binding change
    /// sends it again ([`NodeTarget::refresh_scope`]).
    #[must_use]
    pub fn with_scopes(mut self, scopes: crate::scopes::Scopes) -> Self {
        self.scopes = Some(scopes);
        self
    }

    /// The resource's rollout policy (its `deploy.rollout`, read by the resources contract),
    /// the default when there is none or the block is refused.
    async fn rollout(&self, subject: &Subject) -> ever_one_node_proto::runtime::RolloutSpec {
        use ever_one_node_proto::runtime::{RolloutSpec, Strategy};
        use ever_one_resources_api::deploy::{DeployPolicy, Strategy as Kind};
        let Some(specs) = &self.specs else {
            return RolloutSpec::default();
        };
        let Ok(Some(snapshot)) = specs.get(&subject.resource).await else {
            return RolloutSpec::default();
        };
        let Ok(policy) = DeployPolicy::of(&snapshot.spec) else {
            return RolloutSpec::default();
        };
        let r = policy.rollout;
        RolloutSpec {
            strategy: if matches!(r.strategy, Kind::Recreate) {
                Strategy::Recreate
            } else {
                Strategy::Rolling
            },
            max_surge: r.max_surge,
            max_unavailable: r.max_unavailable,
            min_ready_s: r.min_ready_seconds,
            timeout_s: r.timeout_seconds,
        }
    }

    /// The images the node keeps for `subject` through a prune: what `state` runs, and the
    /// resource's release keep set (its current release and rollback set). Without the release
    /// store, or when it fails, what runs only.
    async fn keep_images(&self, subject: &Subject, state: &NodeState) -> Vec<String> {
        let mut keep: Vec<String> = state.processes.iter().map(|p| p.image.clone()).collect();
        if let Some(releases) = &self.releases {
            match releases
                .keep_set(ever_one_resources_api::slots::KeepScope::Resource(
                    subject.resource.clone(),
                ))
                .await
            {
                Ok(set) => keep.extend(set),
                Err(e) => {
                    tracing::warn!(resource = %subject.resource, error = %e, "target-node: the keep set could not be read");
                }
            }
        }
        keep.sort();
        keep.dedup();
        keep
    }

    /// The same adapter waiting `wait` for an apply, asking every `poll`.
    #[must_use]
    pub const fn with_wait(mut self, wait: Duration, poll: Duration) -> Self {
        self.wait = wait;
        self.poll = poll;
        self
    }

    async fn link(&self, target: &TargetRow) -> Result<AgentLink, TargetError> {
        match self.directory.link(&target.id).await {
            Ok(Some(link)) if link.connected() => Ok(link),
            Ok(_) => Err(TargetError::Unreachable(format!(
                "the agent of `{}` is not linked",
                target.name
            ))),
            Err(e) => Err(TargetError::Transient(e.to_string())),
        }
    }

    async fn node_observed(
        &self,
        link: &AgentLink,
        subject: &Subject,
    ) -> Result<NodeObserved, TargetError> {
        let value = link
            .call(
                OBSERVE,
                json!({ "scope": [compile::scope(subject)] }),
                read_key("observe"),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|e| TargetError::Transient(format!("the node's observation: {e}")))
    }

    async fn task(
        &self,
        link: &AgentLink,
        key: &IdempotencyKey,
    ) -> Result<TaskStatus, TargetError> {
        let value = link
            .call(
                TASK_STATUS,
                json!({ "key": key.as_str() }),
                read_key("status"),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|e| TargetError::Transient(format!("the node's task status: {e}")))
    }

    /// What a failed task means for its key.
    async fn failed(
        &self,
        link: &AgentLink,
        key: &IdempotencyKey,
        status: TaskStatus,
    ) -> TargetError {
        let mut message = status
            .error
            .unwrap_or_else(|| "the node could not apply the state".to_owned());
        // Decision 16a: a cause the node named is said first; one that no retry fixes ends the
        // apply now (a pull may still pass once the image is there: it stays passing).
        if let Some(f) = &status.failure
            && let Some(cause) = &f.cause
        {
            use ever_one_node_proto::runtime::cannot_start::{IMAGE_PULL, INSUFFICIENT};
            let resource = f
                .resource
                .as_deref()
                .map_or_else(String::new, |r| format!(" {{ resource: {r} }}"));
            message = format!("{cause}{resource}: {message}");
            if cause == INSUFFICIENT {
                return TargetError::Capacity(message);
            }
            if cause != IMAGE_PULL {
                return TargetError::Invalid(message);
            }
        }
        let passing = status
            .failure
            .as_ref()
            .is_some_and(|f| f.phase == "engine" || f.phase == "pull");
        if !passing {
            return TargetError::Invalid(message);
        }
        // Clean the key on the node so that asking again with it sends again.
        match link
            .call(
                TASK_CLEAN,
                json!({ "key": key.as_str() }),
                read_key("clean"),
            )
            .await
        {
            Ok(_) => TargetError::Transient(message),
            Err(e) => TargetError::Transient(format!("{message} (and cleaning it: {e})")),
        }
    }

    /// Sends `state` under `key` once and waits for the node: its answer, and whether the key had
    /// already been applied (a replay).
    async fn send(
        &self,
        link: &AgentLink,
        state: &NodeState,
        key: &IdempotencyKey,
    ) -> Result<(Value, bool), TargetError> {
        self.send_command(link, APPLY, json!({ "state": state }), key)
            .await
    }

    /// The workload's routes as its scope of the node's edge (spec H06), under a key
    /// derived from the workload's; the hosts its spec names that are not served, in words. A
    /// node without an edge is fine while the workload has no route.
    async fn send_edge(
        &self,
        link: &AgentLink,
        target: &TargetRow,
        subject: &Subject,
        workload: &Workload,
        key: &IdempotencyKey,
    ) -> Result<Vec<String>, TargetError> {
        let names = self.names.clone().unwrap_or_default();
        let scope = compile::scope(subject);
        // The basic gates' users, read once for every send.
        let users = crate::edge::basic_users(self.config.as_ref(), subject.workspace, workload)
            .await
            .map_err(TargetError::Invalid)?;
        // The layer-4 routes' node ports: kept, lent, or given back.
        let ports = match &self.scopes {
            Some(scopes) => scopes
                .allocate(
                    &target.id,
                    &scope,
                    &subject.workspace.to_string(),
                    &crate::ports::asks(workload),
                )
                .await
                .map_err(|e| match e {
                    ever_one_core::OneError::Conflict(m) => TargetError::Invalid(m),
                    e => TargetError::Transient(e.to_string()),
                })?,
            None => std::collections::BTreeMap::new(),
        };
        let mut again = 0;
        loop {
            let (state, refused) = crate::edge::scope_state(
                &names,
                subject,
                workload,
                &users,
                &ports,
                target.workspace.is_none(),
                generation(0),
            )
            .await
            .map_err(TargetError::Invalid)?;
            // The first send is the apply's (a retry of the apply replays it); one sent again
            // because a refresh got there first is its own.
            let edge_key = if again == 0 {
                IdempotencyKey::derived(&format!("{}:edge", key.as_str()))
            } else {
                IdempotencyKey::derived(&format!("{}:edge:{}", key.as_str(), state.generation))
            };
            let payload = json!({ "scope": scope, "state": state });
            let (answer, replayed) = match self
                .send_command(link, EDGE_APPLY, payload, &edge_key)
                .await
            {
                Ok(answer) => answer,
                Err(TargetError::Unsupported(_)) if !crate::edge::has_scope(workload) => {
                    return Ok(refused);
                }
                Err(TargetError::Unsupported(_)) => {
                    return Err(TargetError::Invalid(
                        "this server's agent has no edge to serve the workload's routes or to \
                         renew its certificate files"
                            .into(),
                    ));
                }
                Err(e) if stale(&e) && again < SEND_AGAIN => {
                    again += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            // A replay confirms an earlier send. It cannot confirm this freshly
            // expanded set of bindings or supersede a later scope refresh.
            if replayed {
                return Ok(refused);
            }
            if answer["generation"]
                .as_u64()
                .is_some_and(|n| n != state.generation)
            {
                return Err(TargetError::Transient(
                    "the node acknowledged another edge generation".into(),
                ));
            }
            // The DNS records of the served hosts follow the node (decision 12a); a store
            // failure here never fails the rollout: the hourly DNS pass catches up.
            let serving = crate::edge::serving(
                subject,
                workload,
                &state,
                target,
                self.relay_name.as_deref(),
            );
            if let Err(e) = names.serving(&serving).await {
                tracing::warn!(target = %target.id, error = %e, "edge: served hosts not recorded");
            }
            let receipt = if refused.is_empty() {
                Receipt::applied(subject, workload, &state, &answer)
            } else {
                None
            };
            if self
                .keep_sent(target, &scope, subject, workload, &state, receipt.as_ref())
                .await?
            {
                return Ok(refused);
            }
            if again >= SEND_AGAIN {
                return Ok(refused);
            }
            // A refresh sent this workload's former scope after this state was made: the
            // rollout's routes are what runs, so they go again, newer.
            again += 1;
        }
    }

    /// Records the scope sent to `target`; `false` when a refresh recorded a newer one
    /// meanwhile. A failed write must not leave an older receipt looking current.
    async fn keep_sent(
        &self,
        target: &TargetRow,
        scope: &str,
        subject: &Subject,
        workload: &Workload,
        state: &ever_one_edge_api::EdgeState,
        receipt: Option<&Receipt>,
    ) -> Result<bool, TargetError> {
        let Some(scopes) = &self.scopes else {
            return Ok(true);
        };
        // A workload whose processes only take certificate files keeps its scope too: a renewal
        // is delivered by sending it again.
        let kept = if crate::edge::has_scope(workload) {
            let declared = workload
                .routes
                .iter()
                .map(|r| (r.name.clone(), r.hosts.clone()))
                .collect();
            scopes
                .record_routes(&target.id, scope, subject, &declared, state, receipt)
                .await
        } else {
            scopes.forget(&target.id, scope).await.map(|()| true)
        };
        kept.map_err(|e| TargetError::Transient(format!("recording the node's edge scope: {e}")))
    }

    /// Sends the scope `scope` that `target` holds again, with each route's hosts as they are now
    /// (spec H06 decision 16): `false` when nothing changed, nothing is recorded or
    /// the target is gone. No process is touched.
    ///
    /// # Errors
    /// The store's, the names', and the node's when it does not take the scope.
    pub async fn refresh_scope(&self, target_id: &str, scope: &str) -> Result<bool, OneError> {
        let (Some(scopes), Some(names)) = (&self.scopes, &self.names) else {
            return Ok(false);
        };
        let Some(target) = self.directory.resolve(target_id).await? else {
            return Ok(false);
        };
        // A platform node is also sent the installation's wildcards (decision 10b).
        let platform = target.workspace.is_none();
        let mut again = 0;
        // After a rollout recorded while a refresh was out, the node may hold the refresh's state
        // made from the rollout's predecessor: the rollout's goes again whatever its hosts.
        let mut force = false;
        loop {
            let Some((sent, receipt)) = scopes.recorded(target_id, scope).await? else {
                return Ok(false);
            };
            let read = sent.state.generation;
            let mut state = sent.state.clone();
            let crate::edge::Refreshed {
                routes,
                mut fresh,
                certificates,
                changed,
            } = crate::edge::refreshed(names, &sent, platform).await?;
            // Each workload route's new node routes take its old ones' place, in order.
            let mut http_routes = Vec::new();
            for r in &state.http_routes {
                match fresh
                    .iter_mut()
                    .find(|(base, _)| crate::edge::of_route(&r.id, base))
                {
                    Some((_, new)) => http_routes.append(new),
                    None => http_routes.push(r.clone()),
                }
            }
            state.http_routes = http_routes;
            state.certificates = certificates;
            if !changed && !force {
                return Ok(false);
            }
            state.generation = generation(read);
            let link = self.link(&target).await?;
            let key = IdempotencyKey::derived(&format!(
                "edge-refresh:{target_id}:{scope}:{}",
                state.generation
            ));
            let payload = json!({ "scope": scope, "state": state });
            let answer = match self.send_command(&link, EDGE_APPLY, payload, &key).await {
                Ok((answer, _)) => answer,
                // A rollout sent a newer scope: start over from what it records.
                Err(e) if stale(&e) && again < SEND_AGAIN => {
                    again += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let receipt = receipt.and_then(|r| r.refreshed(&sent, &state, &answer));
            let serving = crate::edge::serving_routes(
                &sent.subject,
                routes,
                &target,
                self.relay_name.as_deref(),
            );
            if let Err(e) = names.serving(&serving).await {
                tracing::warn!(target = %target_id, error = %e, "edge: served hosts not recorded");
            }
            if scopes
                .replace_routes(target_id, scope, read, &state, receipt.as_ref())
                .await?
                || again >= SEND_AGAIN
            {
                return Ok(true);
            }
            // A rollout recorded its scope while this one was sent: start over from it.
            again += 1;
            force = true;
        }
    }

    /// Sends the command `name` with `payload` under `key` once and waits for the node.
    async fn send_command(
        &self,
        link: &AgentLink,
        name: &str,
        payload: Value,
        key: &IdempotencyKey,
    ) -> Result<(Value, bool), TargetError> {
        let status = self.task(link, key).await?;
        match status.state {
            TaskState::Succeeded => return Ok((status.result, true)),
            TaskState::Failed => return Err(self.failed(link, key, status).await),
            TaskState::InProgress => {}
            TaskState::NotStarted | TaskState::Unknown => {
                match link.call(name, payload, key.clone()).await {
                    Ok(value) => return Ok((value, false)),
                    // Accepted as a task (or a blip on the way): the node's record says.
                    Err(TargetError::Transient(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let deadline = Instant::now() + self.wait;
        loop {
            tokio::time::sleep(self.poll).await;
            let status = self.task(link, key).await?;
            match status.state {
                TaskState::Succeeded => return Ok((status.result, false)),
                TaskState::Failed => return Err(self.failed(link, key, status).await),
                _ if Instant::now() >= deadline => {
                    return Err(TargetError::Transient(
                        "the node is still applying: ask again with the same key".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    fn scoped(
        subject: &Subject,
        workload: &Workload,
        release: Option<&str>,
        holds: compile::NodeVolumes,
    ) -> Result<NodeState, TargetError> {
        let processes =
            compile::compile_for(subject, workload, release).map_err(TargetError::Invalid)?;
        Ok(NodeState {
            inline_volumes: compile::inline_volumes(workload),
            volumes: compile::volumes(subject, workload, holds),
            generation: generation(0),
            networks: if processes.is_empty() {
                Vec::new()
            } else {
                vec![compile::network(subject)]
            },
            processes,
            keep_images: Vec::new(),
            scope: Some(vec![compile::scope(subject)]),
            jobs: compile::jobs(subject, workload, release),
        })
    }
}

/// The lines of the processes that mount a file volume, as the node runs them: such a
/// process's definition on the node covers its files, so a change of their content replaces it
/// and a change of its replicas alone does not, which the base plan cannot see.
fn refine_files(plan: &mut Plan, desired: &Workload, observed: &Observed) {
    use ever_one_deploy_api::workload_target::{PlanAction, template_hash};
    let lowered = compile::lowered(desired);
    let hashes = desired.process_hashes();
    for p in lowered
        .processes
        .iter()
        .filter(|p| compile::mounts_files(desired, &p.name))
    {
        let Some(now) = observed.process(&p.name) else {
            continue;
        };
        let Some(line) = plan.processes.iter_mut().find(|l| l.name == p.name) else {
            continue;
        };
        let same_spec = now.spec_hash.as_deref() == hashes.get(&p.name).map(String::as_str);
        let same_definition = now.template_hash.as_deref() == Some(template_hash(p).as_str());
        match (same_spec, same_definition) {
            (true, false) => {
                line.action = PlanAction::Replace;
                line.reasons = vec!["the files it mounts changed".to_owned()];
            }
            (false, true) => {
                line.action = PlanAction::UpdateInPlace;
                line.reasons = vec![format!(
                    "replicas {} → {}",
                    now.desired_replicas, p.replicas
                )];
            }
            _ => {}
        }
    }
    let restarts = plan
        .processes
        .iter()
        .filter(|c| c.action == PlanAction::Replace)
        .count();
    plan.warnings
        .retain(|w| !w.starts_with("this will restart "));
    if restarts > 0 {
        plan.warnings
            .insert(0, format!("this will restart {restarts} process(es)"));
    }
}

/// The condition of a process whose running replicas the node lists names for (spec 026 / H05
/// decision 5): its reason holds the names every one of them is reached by on its network,
/// spaces between. Absent where the agent lists none (one that predates them) or nothing runs.
pub const ANSWERS_ON: &str = "answers-on";

/// The line of the process that answers on the workload's host (spec 026 / H05 decision 5):
/// where its running replicas are not reached by it yet, the node makes them answer by it with
/// no restart ("answers on `<host>`, no restart"); a replaced one says it too. Nothing where the
/// node cannot tell ([`ANSWERS_ON`] absent).
fn refine_hosts(plan: &mut Plan, desired: &Workload, observed: &Observed) {
    use ever_one_deploy_api::workload_target::PlanAction;
    let Some(internal) = desired.internal_host.as_ref() else {
        return;
    };
    let answers = desired
        .processes
        .iter()
        .any(|p| p.name == internal.process && !p.ports.is_empty());
    if !answers || observed.subject.instance.is_some() {
        return;
    }
    let names = observed
        .process(&internal.process)
        .and_then(|now| now.condition(ANSWERS_ON))
        .and_then(|c| c.reason.as_deref());
    if names.is_none_or(|names| names.split(' ').any(|n| n == internal.host)) {
        return;
    }
    let Some(line) = plan
        .processes
        .iter_mut()
        .find(|l| l.name == internal.process)
    else {
        return;
    };
    match line.action {
        PlanAction::Noop | PlanAction::UpdateInPlace => {
            line.action = PlanAction::UpdateInPlace;
            line.reasons
                .push(format!("answers on `{}`, no restart", internal.host));
        }
        PlanAction::Replace => line.reasons.push(format!("answers on `{}`", internal.host)),
        PlanAction::Create | PlanAction::Delete => {}
    }
}

fn process_state(replicas: u32, restart: Restart, current: &[&ObservedContainer]) -> ProcessState {
    let ready_now = current.iter().filter(|c| ready(c)).count();
    if usize::try_from(replicas).is_ok_and(|n| ready_now >= n) {
        return ProcessState::Running;
    }
    let looping = current
        .iter()
        .any(|c| c.state == "restarting" || (c.restarts >= CRASH_LOOP_RESTARTS && !ready(c)));
    if looping {
        return ProcessState::Degraded;
    }
    if current.is_empty() {
        return ProcessState::Pending;
    }
    let ended = current
        .iter()
        .all(|c| matches!(c.state.as_str(), "exited" | "dead"));
    if ended {
        let clean = current.iter().all(|c| c.exit_code == Some(0));
        return match restart {
            Restart::Never => ProcessState::Stopped,
            Restart::OnFailure if clean => ProcessState::Stopped,
            _ => ProcessState::Degraded,
        };
    }
    if current.iter().any(|c| running(c) && !ready(c)) {
        return ProcessState::NotReady;
    }
    ProcessState::Starting
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// What the node states about a process: `ready`, and a `crash-loop` while it is degraded.
fn conditions(state: ProcessState, current: &[&ObservedContainer]) -> Vec<Condition> {
    let mut out = vec![Condition {
        kind: "ready".into(),
        status: state == ProcessState::Running,
        reason: None,
        message: None,
    }];
    if current.iter().any(|c| c.root) {
        out.push(Condition {
            kind: "runs-as-root".into(),
            status: true,
            reason: Some("no-user".into()),
            message: Some("neither the process nor its image names a user: it runs as root".into()),
        });
    }
    if state == ProcessState::Degraded {
        let restarts: u32 = current.iter().map(|c| c.restarts).sum();
        out.push(Condition {
            kind: "crash-loop".into(),
            status: true,
            reason: Some(
                if current.iter().any(|c| c.oom_killed) {
                    "oom-killed"
                } else {
                    "restarting"
                }
                .into(),
            ),
            message: Some(format!("restarted {restarts} time(s)")),
        });
    }
    // Spec 026 / H05 decision 5: the names every running replica is reached by.
    let up: Vec<&&ObservedContainer> = current.iter().filter(|c| running(c)).collect();
    if let Some(first) = up.first()
        && up.iter().all(|c| !c.aliases.is_empty())
    {
        let mut names: Vec<&str> = first
            .aliases
            .iter()
            .filter(|a| up.iter().all(|c| c.aliases.contains(a)))
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        names.dedup();
        out.push(Condition {
            kind: ANSWERS_ON.into(),
            status: true,
            reason: Some(names.join(" ")),
            message: None,
        });
    }
    out
}

/// One `logs.range` read.
async fn read_lines(link: &AgentLink, range: &LogRange) -> Result<Vec<NodeLogLine>, TargetError> {
    let value = link
        .call(
            LOGS_RANGE,
            serde_json::to_value(range).unwrap_or_default(),
            read_key("logs"),
        )
        .await?;
    serde_json::from_value(value["lines"].clone())
        .map_err(|e| TargetError::Transient(format!("the node's log lines: {e}")))
}

/// A node's line as the platform's.
fn log_line(line: NodeLogLine) -> LogLine {
    LogLine {
        cursor: line.cursor,
        process: line.process,
        replica: line.replica,
        output: if line.stderr {
            LogOutput::Stderr
        } else {
            LogOutput::Stdout
        },
        time_unix_ms: i64::try_from(line.at_ns / 1_000_000).unwrap_or(i64::MAX),
        message: line.text,
    }
}

/// The node's answer as the platform's observation of `subject`.
#[must_use]
pub fn observed(subject: &Subject, node: &NodeObserved) -> Observed {
    let resource = subject.key();
    let mine: Vec<&ObservedContainer> = node
        .containers
        .iter()
        .filter(|c| {
            c.environment == subject.environment
                && c.key
                    .strip_prefix(resource.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .collect();
    let mut seen = BTreeSet::new();
    let mut processes = Vec::new();
    for spec in node
        .desired
        .iter()
        .filter(|p| p.resource == resource && p.environment == subject.environment)
    {
        seen.insert(spec.process.clone());
        let key = spec.key();
        let (current, old): (Vec<&ObservedContainer>, Vec<&ObservedContainer>) = mine
            .iter()
            .filter(|c| c.key == key)
            .partition(|c| c.template == spec.template);
        let old_ready: Vec<&&ObservedContainer> = old.iter().filter(|c| ready(c)).collect();
        let state = process_state(spec.replicas, spec.restart, &current);
        processes.push(ProcessObserved {
            name: spec.process.clone(),
            spec_hash: spec.spec_hash.clone(),
            template_hash: spec.template.clone(),
            desired_replicas: spec.replicas,
            ready_replicas: count(current.iter().filter(|c| ready(c)).count()),
            previous: (!old_ready.is_empty()).then(|| PreviousDefinition {
                spec_hash: old_ready.first().and_then(|c| c.spec_hash.clone()),
                image_digest: old_ready.first().and_then(|c| digest(&c.image)),
                ready_replicas: count(old_ready.len()),
            }),
            image_digest: digest(&spec.image),
            restarts: current.iter().map(|c| c.restarts).sum(),
            last_exit: current
                .iter()
                .filter(|c| !running(c))
                .find_map(|c| c.exit_code.map(|code| (code, c.oom_killed)))
                .map(|(code, oom)| ExitInfo {
                    code: i32::try_from(code).unwrap_or(-1),
                    reason: (oom || code != 0)
                        .then(|| if oom { "oom-killed" } else { "error" }.to_owned()),
                }),
            state,
            conditions: {
                let mut c = conditions(state, &current);
                if let Some(failed) = node.rollouts.iter().find(|r| {
                    r.key == key
                        && Some(&r.template) == spec.template.as_ref()
                        && r.state == ever_one_node_proto::runtime::RolloutStatus::FAILED
                }) {
                    c.push(Condition {
                        kind: ROLLOUT_FAILED.into(),
                        status: true,
                        reason: Some(failed.cause.clone().unwrap_or_else(|| {
                            ever_one_node_proto::runtime::RolloutStatus::TIMEOUT.into()
                        })),
                        message: failed.reason.clone(),
                    });
                }
                c
            },
        });
    }
    // Containers of the workload whose process is no longer asked for (an apply that stopped
    // halfway): they are reported, so a plan deletes them.
    for c in &mine {
        let name = c.key[resource.len() + 1..].to_owned();
        if seen.insert(name.clone()) {
            let left: Vec<&&ObservedContainer> = mine.iter().filter(|o| o.key == c.key).collect();
            let ready = left.iter().filter(|o| running(o)).count();
            processes.push(ProcessObserved {
                name,
                spec_hash: None,
                template_hash: c.template.clone(),
                desired_replicas: 0,
                ready_replicas: count(ready),
                previous: None,
                image_digest: digest(&c.image),
                restarts: 0,
                last_exit: None,
                state: if ready > 0 {
                    ProcessState::Running
                } else {
                    ProcessState::Stopped
                },
                conditions: Vec::new(),
            });
        }
    }
    Observed {
        subject: subject.clone(),
        processes,
        routes: Vec::new(),
        volumes: held_volumes(node),
    }
}

/// The workload's volumes the node holds, by what the workload calls them (spec 034 / H13).
fn held_volumes(node: &NodeObserved) -> Vec<ever_one_deploy_api::workload_target::PartObserved> {
    node.volumes
        .iter()
        .filter_map(|v| v.part.as_ref())
        .chain(&node.inline_volumes)
        .map(|p| ever_one_deploy_api::workload_target::PartObserved {
            name: p.name.clone(),
            hash: Some(p.hash.clone()),
        })
        .collect()
}

/// What an apply changed, from the node's plan: the plan's lines that change something, or
/// nothing when the node had nothing to do.
fn changed(plan: &Plan, value: &Value) -> Vec<String> {
    let node: NodePlan = serde_json::from_value(value["plan"].clone()).unwrap_or_default();
    if node.is_empty() {
        return Vec::new();
    }
    plan.processes
        .iter()
        .filter(|line| line.action != PlanAction::Noop)
        .map(|line| line.name.clone())
        .collect()
}

#[async_trait]
impl WorkloadTarget for NodeTarget {
    fn kind(&self) -> TargetKind {
        TargetKind::Node
    }

    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        // The node's facts (architecture, region, GPU) as the registry computed them, and what
        // the agent runs: containers with TCP and UDP ports, and what follows.
        let mut caps = target.capabilities.clone();
        caps.protocols = Protocols {
            tcp: true,
            udp: true,
            http: false,
        };
        caps.public_ingress = false;
        // Named volumes in the engine's data root (spec 034 / H13): one pool, `default`;
        // `dir` always, and `image`, encryption and IO limits where the agent reports it holds
        // them.
        caps.volumes = VolumeSupport::Local;
        if caps.volume_drivers.is_empty() {
            caps.volume_drivers = vec!["dir".to_owned()];
        }
        caps.storage_classes = vec![ever_one_node_proto::volume::DEFAULT_POOL.to_owned()];
        // Privilege (a privileged container, host devices, capabilities outside the allow-list)
        // on a workspace's own server only, where placing it writes an audit row; never on a
        // platform target (decision 11).
        caps.privileged_allowed = target.workspace.is_some();
        // Bind volumes (spec 034 / H13 decision 12): the same, a workspace's own server only.
        caps.bind_mounts = target.workspace.is_some();
        caps.exec = false;
        caps.logs = true;
        caps.metrics = false;
        // Scheduled jobs: the agent fires them; an older agent ignores the state's `jobs`.
        caps.jobs = true;
        // One-off and system runs: an agent older than `run.start` answers `unsupported`, which
        // the verbs pass on.
        caps.jobs_one_off = true;
        // Runs inside a replica (spec 040 decision 16) where the agent says it runs them
        // (`extra.jobs.exec` in its facts): the node's own claim, kept as the registry read it.
        caps
    }

    async fn plan(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        let mut problems = compile::problems(desired);
        problems.extend(compile::encryption_problems(desired));
        // Jobs inside a replica (spec 040 decision 16) only where the agent says it runs them:
        // an older one reads `exec` not and would run each in a container of its own.
        if !WorkloadTarget::capabilities(self, target).jobs_exec_mode {
            for name in compile::exec_jobs(desired) {
                problems.push(format!(
                    "job `{name}`: a job inside a replica needs a server whose agent runs them"
                ));
            }
        }
        if compile::binds(desired) && target.workspace.is_none() {
            problems.push(
                "bind volumes run only on a workspace's own server, never on a platform one".into(),
            );
        }
        problems.extend(crate::edge::problems(desired));
        problems.extend(crate::edge::l4_problems(
            desired,
            &WorkloadTarget::capabilities(self, target).edge_modules,
        ));
        if crate::edge::needs_names(desired) && self.names.is_none() {
            problems.push("routes on a server need the domains plugin, which names them".into());
        }
        if !desired.l4_routes.is_empty() && self.scopes.is_none() {
            problems.push(
                "layer-4 routes on a server need the node target's store, which lends their node \
                 ports"
                    .into(),
            );
        }
        if !problems.is_empty() {
            return Err(TargetError::Invalid(problems.join("; ")));
        }
        let mut plan = Plan::diff(desired, observed);
        refine_files(&mut plan, desired, observed);
        refine_hosts(&mut plan, desired, observed);
        // H03 decision 2 / H05 decision 16a: a stop-first replace is said before the deploy.
        for p in desired.processes.iter().filter(|p| p.singleton) {
            if plan.process(&p.name).is_some_and(|line| {
                line.action == ever_one_deploy_api::workload_target::PlanAction::Replace
            }) {
                plan.warnings.push(format!(
                    "`{}` is a singleton: its replica stops before the new one starts, so it does not run in between",
                    p.name
                ));
            }
        }
        Ok(plan)
    }

    async fn apply(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        if plan
            .desired
            .routes
            .iter()
            .any(|r| r.auth == ever_one_deploy_api::workload::RouteAuth::App)
        {
            return Err(TargetError::unsupported(
                "private apps require a verified gateway plan",
            ));
        }
        if let Some(scopes) = &self.scopes
            && let Some(sent) = scopes
                .sent(&target.id, &compile::scope(&plan.subject))
                .await
                .map_err(|_| {
                    TargetError::Transient("cannot verify the workload's existing routes".into())
                })?
            && sent.state.http_routes.iter().any(|r| r.auth.is_app())
        {
            return Err(TargetError::unsupported(
                "a private app cannot be replaced by an ordinary workload",
            ));
        }
        // A release's secrets are references to it: the node fetches them (spec 025).
        // Decision 6's drivers for what this node holds.
        let holds = compile::NodeVolumes::of(
            &WorkloadTarget::capabilities(self, target),
            target.workspace.is_none(),
        );
        let suspended = if plan.desired.jobs.is_empty() {
            Vec::new()
        } else {
            self.suspended_jobs(&plan.subject).await?
        };
        let mut state = Self::scoped(&plan.subject, &plan.desired, cx.release.as_deref(), holds)?;
        compile::suspend(&mut state.jobs, &suspended);
        state.keep_images = self.keep_images(&plan.subject, &state).await;
        if !state.processes.is_empty() {
            use ever_one_node_proto::runtime::{RolloutSpec, Strategy};
            let rollout = self.rollout(&plan.subject).await;
            for p in &mut state.processes {
                // A singleton (compiled as `recreate`) keeps the strategy, with the resource's
                // timeout.
                let singleton = p.rollout.is_some_and(|r| r.strategy == Strategy::Recreate);
                p.rollout = Some(if singleton {
                    RolloutSpec {
                        strategy: Strategy::Recreate,
                        ..rollout
                    }
                } else {
                    rollout
                });
            }
        }
        let link = self.link(target).await?;
        // The certificates its processes take into files, recorded before the node may ask for
        // them.
        if let Some(names) = &self.names {
            crate::edge::record_delivered(names, &plan.subject, &plan.desired)
                .await
                .map_err(|e| TargetError::Transient(e.to_string()))?;
        }
        let (value, replayed) = self.send(&link, &state, &key).await?;
        let refused = self
            .send_edge(&link, target, &plan.subject, &plan.desired, &key)
            .await?;
        for host in refused {
            tracing::info!(subject = %plan.subject.key(), %host, "edge: a host is not served");
        }
        // Spec 026 / H05 decision 5: a replica the node moved to a new address to answer on its
        // host (the engine refused its old one), as the node's plan says.
        let node: NodePlan = serde_json::from_value(value["plan"].clone()).unwrap_or_default();
        for r in node.rejoined.iter().filter(|r| r.new_address.is_some()) {
            tracing::warn!(
                subject = %plan.subject.key(),
                container = %r.container,
                address = r.new_address.as_deref().unwrap_or_default(),
                "target-node: a replica answers on its host at a new address"
            );
        }
        Ok(Applied {
            changed: if replayed {
                Vec::new()
            } else {
                changed(plan, &value)
            },
            replayed,
        })
    }

    async fn observe(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let link = self.link(target).await?;
        let mut current = observed(subject, &self.node_observed(&link, subject).await?);
        if let Some(scopes) = &self.scopes
            && let Some((sent, receipt)) = scopes
                .recorded(&target.id, &compile::scope(subject))
                .await
                .map_err(|e| TargetError::Transient(e.to_string()))?
        {
            if sent.subject != *subject {
                return Err(TargetError::Transient(
                    "the recorded node scope belongs to another subject".into(),
                ));
            }
            current.routes = Receipt::observed(&sent, receipt.as_ref());
        }
        Ok(current)
    }

    async fn logs(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        let link = self.link(target).await?;
        let limit = query.effective_limit();
        let mut range = LogRange {
            scope: compile::scope(subject),
            process: query.process.clone(),
            replica: query.replica,
            after: query.after.clone(),
            tail: query.after.is_none().then_some(query.tail).flatten(),
            limit,
        };
        // The first read answers now (an unreachable node is the caller's error); the rest,
        // and a follow, go through the stream.
        let first = read_lines(&link, &range).await?;
        let (tx, stream) = LogStream::channel();
        let poll = self.poll.max(Duration::from_millis(200));
        tokio::spawn(async move {
            let mut sent = 0u32;
            let mut batch = first;
            loop {
                for line in batch {
                    range.after = Some(line.cursor.clone());
                    if tx.send(Ok(log_line(line))).await.is_err() {
                        return;
                    }
                    sent += 1;
                }
                if !query.follow || sent >= limit {
                    return;
                }
                tokio::time::sleep(poll).await;
                if tx.is_closed() {
                    return;
                }
                range.tail = None;
                range.limit = limit - sent;
                batch = match read_lines(&link, &range).await {
                    Ok(lines) => lines,
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                };
            }
        });
        Ok(stream)
    }

    async fn exec(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        Err(TargetError::unsupported("exec"))
    }

    async fn metrics(
        &self,
        _cx: &TargetCx,
        _target: &TargetRow,
        _subject: &Subject,
        _query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        Err(TargetError::unsupported("metrics"))
    }

    async fn destroy(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let state = Self::scoped(
            subject,
            &Workload::empty(),
            None,
            compile::NodeVolumes::default(),
        )?;
        let link = self.link(target).await?;
        self.send(&link, &state, &key).await?;
        self.send_edge(&link, target, subject, &Workload::empty(), &key)
            .await
            .map(|_| ())
    }

    async fn prepull(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        desired: &Workload,
    ) -> Result<(), TargetError> {
        // Decision 19: the agent pulls what it does not hold in the background, each image
        // as an apply would (with a credential One mints for the pull), and answers at once. An
        // agent older than the command pulls at the rollout.
        let images: Vec<String> = desired
            .processes
            .iter()
            .map(|p| p.image.reference())
            .filter(|image| by_digest(image))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .take(PREPULL_MAX)
            .collect();
        if images.is_empty() {
            return Ok(());
        }
        let link = self.link(target).await?;
        let ask = Prepull {
            workspace: subject.workspace.to_string(),
            resource: subject.key(),
            images,
        };
        let payload = serde_json::to_value(&ask)
            .map_err(|e| TargetError::Invalid(format!("the pre-pull: {e}")))?;
        match link
            .call(IMAGES_PREPULL, payload, read_key("prepull"))
            .await
        {
            Ok(_) | Err(TargetError::Unsupported(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn run(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: RunRequest,
        key: IdempotencyKey,
    ) -> Result<RunHandle, TargetError> {
        // A run inside a replica (spec 040 decision 16) only reaches an agent that says it runs
        // one: an older one would start a container of its own instead.
        // A host task (spec 040 decision 27) only reaches an agent that says it runs one: an
        // older one would not read its template.
        if request.host_as.is_some() && !WorkloadTarget::capabilities(self, target).jobs_host_tasks
        {
            return Err(TargetError::unsupported(
                "a host task on this server (its agent does not say it runs one)",
            ));
        }
        if request.mode == ever_one_deploy_api::workload::JobMode::Exec
            && !WorkloadTarget::capabilities(self, target).jobs_exec_mode
        {
            return Err(TargetError::unsupported(
                "a run inside a replica on this server (its agent does not say it runs one)",
            ));
        }
        let start = run_start(subject, request, &key)?;
        let link = self.link(target).await?;
        let payload = serde_json::to_value(&start)
            .map_err(|e| TargetError::Invalid(format!("the run: {e}")))?;
        let answer = link.call(RUN_START, payload, key.clone()).await?;
        let report: RunReport = serde_json::from_value(answer)
            .map_err(|e| TargetError::Transient(format!("the node's answer to a run: {e}")))?;
        Ok(RunHandle {
            run_key: key.as_str().to_owned(),
            target_ref: report.container,
        })
    }

    async fn run_status(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        _subject: &Subject,
        run: &RunHandle,
    ) -> Result<RunStatus, TargetError> {
        let link = self.link(target).await?;
        let payload = serde_json::to_value(RunAsk {
            key: run.run_key.clone(),
        })
        .map_err(|e| TargetError::Invalid(e.to_string()))?;
        let answer = link
            .call(RUN_STATUS, payload, read_key("run-status"))
            .await?;
        let report: RunReport = serde_json::from_value(answer)
            .map_err(|e| TargetError::Transient(format!("the node's run status: {e}")))?;
        Ok(run_status(&report))
    }

    async fn run_cancel(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        _subject: &Subject,
        run: &RunHandle,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        let payload = serde_json::to_value(RunAsk {
            key: run.run_key.clone(),
        })
        .map_err(|e| TargetError::Invalid(e.to_string()))?;
        link.call(RUN_CANCEL, payload, key).await.map(|_| ())
    }

    async fn suspend_jobs(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        suspended: &[String],
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        let ask = JobsSuspend {
            scope: compile::scope(subject),
            as_of: now_micros(),
            suspended: suspended.to_vec(),
        };
        let payload = serde_json::to_value(&ask)
            .map_err(|e| TargetError::Invalid(format!("the suspension: {e}")))?;
        link.call(JOBS_SUSPEND, payload, read_key("jobs-suspend"))
            .await
            .map(|_| ())
    }

    async fn server_task(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        task: ever_one_deploy_api::workload_target::ServerTask,
        key: IdempotencyKey,
    ) -> Result<ever_one_deploy_api::workload_target::ServerTaskOutcome, TargetError> {
        use ever_one_node_proto::job::{SERVER_TASK, ServerTaskAsk, ServerTaskReport};
        let link = self.link(target).await?;
        let ask = ServerTaskAsk {
            task: task.as_str().to_owned(),
        };
        let payload = serde_json::to_value(&ask)
            .map_err(|e| TargetError::Invalid(format!("the task: {e}")))?;
        let answer = link.call(SERVER_TASK, payload, key).await?;
        let ended: ServerTaskReport = serde_json::from_value(answer)
            .map_err(|e| TargetError::Transient(format!("the node's answer to a task: {e}")))?;
        Ok(ever_one_deploy_api::workload_target::ServerTaskOutcome {
            succeeded: ended.state == "succeeded",
            skipped: ended.state == "skipped",
            summary: ended.summary,
            tail: ended.tail,
        })
    }

    async fn export(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        // A-H05-17: what the node runs for the workload, as a Compose file plain engine
        // tools run elsewhere. Nothing running is the caller's mistake.
        let _ = cx;
        let link = self.link(target).await?;
        let node = self.node_observed(&link, subject).await?;
        if node.desired.is_empty() {
            return Err(TargetError::Invalid(format!(
                "nothing of `{}` runs on `{}`",
                subject.key(),
                target.name
            )));
        }
        let text = crate::export::compose(&subject.resource, &node.desired)
            .map_err(TargetError::Invalid)?;
        Ok(ExportArtifacts {
            artifacts: vec![ever_one_deploy_api::workload_target::Artifact {
                name: "compose.yaml".into(),
                kind: ever_one_deploy_api::workload_target::ArtifactKind::Compose,
                media_type: "application/yaml".into(),
                content: ever_one_deploy_api::workload_target::ArtifactContent::Inline(text),
            }],
        })
    }
}

/// The node's volume verbs (spec 034 / H13 decision 3) over the `volume.*` commands.
#[async_trait]
impl ever_one_deploy_api::volume_target::VolumeTarget for NodeTarget {
    fn kind(&self) -> TargetKind {
        TargetKind::Node
    }

    fn capabilities(
        &self,
        _target: &TargetRow,
    ) -> ever_one_deploy_api::volume_target::VolumeCapabilities {
        ever_one_deploy_api::volume_target::VolumeCapabilities {
            drivers: vec![ever_one_deploy_api::volume_target::VolumeDriver::Dir],
            // Encrypted `image` volumes rotate on the node (decision 21); the agent
            // refuses a re-encryption it cannot throttle, with the reason.
            rekey: true,
            reencrypt: true,
            // `native` snapshots of `image` volumes on a pool that copies by reference, archives
            // of the others (decision 25).
            snapshots: vec![
                ever_one_deploy_api::volume_target::SnapshotKind::Native,
                ever_one_deploy_api::volume_target::SnapshotKind::Archive,
            ],
            // Into the same volume (decision 26); a restore into a new one is a clone.
            restore: true,
            // Emptied in place, `dir` and `image` alike (decision 27).
            wipe: true,
            ..ever_one_deploy_api::volume_target::VolumeCapabilities::default()
        }
    }

    async fn inspect(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
    ) -> Result<ever_one_deploy_api::volume_target::VolumeInfo, TargetError> {
        let held = self.node_volume(target, &volume.external_name).await?;
        Ok(ever_one_deploy_api::volume_target::VolumeInfo {
            state: state_of(&held),
            size_bytes: Some(u64::from(volume.size_gib) * 1024 * 1024 * 1024),
            used_bytes: held.used_bytes,
            used_inodes: held.used_inodes,
            node: Some(target.id.clone()),
            key_version: None,
            consumers: Vec::new(),
        })
    }

    async fn locate(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
    ) -> Result<ever_one_deploy_api::volume_target::VolumeLocation, TargetError> {
        let held = self.node_volume(target, &volume.external_name).await?;
        let state = state_of(&held);
        Ok(ever_one_deploy_api::volume_target::VolumeLocation {
            target: target.id.clone(),
            node: Some(target.id.clone()),
            engine_name: Some(held.name),
            pvc: None,
            namespace: None,
            consumers: Vec::new(),
            owner_uid: None,
            state,
        })
    }

    async fn snapshot(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        spec: &ever_one_deploy_api::volume_target::SnapshotSpec,
    ) -> Result<ever_one_deploy_api::volume_target::Snapshot, TargetError> {
        if spec.consistency == ever_one_deploy_api::volume_target::Consistency::App {
            return Err(TargetError::Unsupported(
                "an `app` snapshot runs the volume's hooks in a consumer, which nodes do not yet"
                    .into(),
            ));
        }
        let link = self.link(target).await?;
        let value = link
            .call(
                ever_one_node_proto::volume::VOLUME_SNAPSHOT,
                json!(ever_one_node_proto::volume::VolumeSnapshotAsk {
                    name: volume.external_name.clone(),
                    snapshot: spec.id.clone(),
                    kind: ever_one_node_proto::volume::NodeSnapshotKind::default(),
                }),
                read_key("volume-snapshot"),
            )
            .await?;
        let taken: ever_one_node_proto::volume::VolumeSnapshotOnNode =
            serde_json::from_value(value)
                .map_err(|e| TargetError::Transient(format!("the node's snapshot: {e}")))?;
        Ok(snapshot_of(volume, spec, taken))
    }

    async fn restore(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        spec: &ever_one_deploy_api::volume_target::RestoreSpec,
    ) -> Result<(), TargetError> {
        let kind = restorable(volume, spec)?;
        let link = self.link(target).await?;
        link.call(
            ever_one_node_proto::volume::VOLUME_RESTORE,
            json!(ever_one_node_proto::volume::VolumeSnapshotAsk {
                name: volume.external_name.clone(),
                snapshot: spec.snapshot.id.clone(),
                kind,
            }),
            read_key("volume-restore"),
        )
        .await
        .map(|_| ())
    }

    async fn wipe(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        link.call(
            ever_one_node_proto::volume::VOLUME_WIPE,
            json!(ever_one_node_proto::volume::VolumeName {
                name: volume.external_name.clone(),
            }),
            read_key("volume-wipe"),
        )
        .await
        .map(|_| ())
    }

    async fn list(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
    ) -> Result<Vec<ever_one_deploy_api::volume_target::ListedVolume>, TargetError> {
        let link = self.link(target).await?;
        let answer = link
            .call(
                ever_one_node_proto::volume::VOLUME_LIST,
                json!({}),
                read_key("volume-list"),
            )
            .await?;
        let held: Vec<ever_one_node_proto::volume::VolumeOnNode> =
            serde_json::from_value(answer["volumes"].clone())
                .map_err(|e| TargetError::Transient(format!("the node's volume list: {e}")))?;
        Ok(held
            .into_iter()
            .map(|v| ever_one_deploy_api::volume_target::ListedVolume {
                external_name: v.name,
                resource: v.id,
                size_bytes: None,
                encrypted: v.encrypted,
            })
            .collect())
    }

    async fn delete_snapshot(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        snapshot: &ever_one_deploy_api::volume_target::Snapshot,
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        link.call(
            ever_one_node_proto::volume::VOLUME_SNAPSHOT_DELETE,
            json!(ever_one_node_proto::volume::VolumeSnapshotAsk {
                name: volume.external_name.clone(),
                snapshot: snapshot.id.clone(),
                kind: ever_one_node_proto::volume::NodeSnapshotKind::default(),
            }),
            read_key("volume-snapshot"),
        )
        .await
        .map(|_| ())
    }

    async fn rekey(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        spec: ever_one_deploy_api::volume_target::RekeySpec,
    ) -> Result<(), TargetError> {
        self.rotate(
            target,
            ever_one_node_proto::volume::VOLUME_REKEY,
            ever_one_node_proto::volume::VolumeRotate {
                name: volume.external_name.clone(),
                from_version: spec.from_version,
                to_version: spec.to_version,
                rate_mibps: None,
            },
        )
        .await
    }

    async fn reencrypt(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        spec: ever_one_deploy_api::volume_target::ReencryptSpec,
    ) -> Result<(), TargetError> {
        self.rotate(
            target,
            ever_one_node_proto::volume::VOLUME_REENCRYPT,
            ever_one_node_proto::volume::VolumeRotate {
                name: volume.external_name.clone(),
                from_version: spec.from_version,
                to_version: spec.to_version,
                rate_mibps: Some(spec.rate_mibps),
            },
        )
        .await
    }

    async fn delete(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &ever_one_deploy_api::volume_target::VolumeRef,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        link.call(
            ever_one_node_proto::volume::VOLUME_DELETE,
            json!({ "name": volume.external_name }),
            key,
        )
        .await
        .map(|_| ())
    }
}

/// A snapshot as One records it, from the node's answer (decision 25): `native` or an `archive`
///, on the node, `crash`-consistent, under the volume's key version when it is
/// encrypted (the copy is of the encrypted image, and the archive is encrypted under its key).
pub(crate) fn snapshot_of(
    volume: &ever_one_deploy_api::volume_target::VolumeRef,
    spec: &ever_one_deploy_api::volume_target::SnapshotSpec,
    taken: ever_one_node_proto::volume::VolumeSnapshotOnNode,
) -> ever_one_deploy_api::volume_target::Snapshot {
    ever_one_deploy_api::volume_target::Snapshot {
        id: spec.id.clone(),
        kind: match taken.kind {
            ever_one_node_proto::volume::NodeSnapshotKind::Native => {
                ever_one_deploy_api::volume_target::SnapshotKind::Native
            }
            ever_one_node_proto::volume::NodeSnapshotKind::Archive => {
                ever_one_deploy_api::volume_target::SnapshotKind::Archive
            }
        },
        location: ever_one_deploy_api::volume_target::SnapshotLocation::Node,
        location_ref: taken.location_ref,
        size_bytes: taken.size_bytes,
        consistency: ever_one_deploy_api::volume_target::Consistency::Crash,
        key_version: volume.encrypted.then_some(volume.key_version),
    }
}

/// Whether the node restores `spec` into `volume` (decision 26), and how it keeps
/// the snapshot: into the same volume only (a restore into a new one is a clone), from a
/// `native` snapshot or an `archive`, and, for an encrypted volume, one taken under the key
/// version it holds now (a rotation rekeys both kinds, so an older one opens with a
/// key the rotation removed).
pub(crate) fn restorable(
    volume: &ever_one_deploy_api::volume_target::VolumeRef,
    spec: &ever_one_deploy_api::volume_target::RestoreSpec,
) -> Result<ever_one_node_proto::volume::NodeSnapshotKind, TargetError> {
    use ever_one_deploy_api::volume_target::{SnapshotKind, SnapshotLocation};
    use ever_one_node_proto::volume::NodeSnapshotKind;
    if spec.into.is_some() {
        return Err(TargetError::Unsupported(
            "a restore into a new volume is a clone, which nodes do not do yet".into(),
        ));
    }
    // An archive uploaded to storage (H15) comes back through a stream, not from the node's pool.
    if spec.snapshot.location != SnapshotLocation::Node {
        return Err(TargetError::Unsupported(format!(
            "`{}` is not kept on the node, which restores only what its pool holds",
            spec.snapshot.id
        )));
    }
    let kind = match spec.snapshot.kind {
        SnapshotKind::Native => NodeSnapshotKind::Native,
        SnapshotKind::Archive => NodeSnapshotKind::Archive,
        SnapshotKind::Csi => {
            return Err(TargetError::Unsupported(format!(
                "`{}` is a CSI snapshot, which a node does not keep",
                spec.snapshot.id
            )));
        }
    };
    if volume.encrypted && spec.snapshot.key_version != Some(volume.key_version) {
        return Err(TargetError::Invalid(format!(
            "`{}` was taken under key version {}, and `{}` is under version {} now: a rotation \
             since removed the key that opens it",
            spec.snapshot.id,
            spec.snapshot
                .key_version
                .map_or_else(|| "none".to_owned(), |v| v.to_string()),
            volume.id,
            volume.key_version
        )));
    }
    Ok(kind)
}

/// A rotation as the node answered it (decision 21): done, or a re-encryption still
/// running, which leaves the rotation under way (a transient failure), so its next run asks again
/// and ends it once the node is done.
pub(crate) fn rotation_done(
    answer: &ever_one_node_proto::volume::VolumeRotation,
) -> Result<(), TargetError> {
    match answer.state {
        ever_one_node_proto::volume::RotationState::Done => Ok(()),
        ever_one_node_proto::volume::RotationState::Running => {
            Err(TargetError::Transient(format!(
                "the re-encryption of `{}` to key version {} is still running on its node: run the \
             rotation again to finish it",
                answer.name, answer.to_version
            )))
        }
    }
}

/// The state of a volume as its node holds it: `locked` while the node has not opened an
/// encrypted one since it started (decision 20), `available` otherwise.
fn state_of(
    held: &ever_one_node_proto::volume::VolumeOnNode,
) -> ever_one_deploy_api::volume_target::VolumeState {
    if held.locked {
        ever_one_deploy_api::volume_target::VolumeState::Locked
    } else {
        ever_one_deploy_api::volume_target::VolumeState::Available
    }
}

impl NodeTarget {
    /// A key rotation of a volume on the node: `command` (`volume.rekey` or
    /// `volume.reencrypt`) under a key of its own each time, so a rerun asks the node again.
    async fn rotate(
        &self,
        target: &TargetRow,
        command: &str,
        ask: ever_one_node_proto::volume::VolumeRotate,
    ) -> Result<(), TargetError> {
        let link = self.link(target).await?;
        let value = link
            .call(command, json!(ask), read_key("volume-rotation"))
            .await?;
        let answer: ever_one_node_proto::volume::VolumeRotation = serde_json::from_value(value)
            .map_err(|e| TargetError::Transient(format!("the node's rotation: {e}")))?;
        rotation_done(&answer)
    }

    /// The node's volume `name` with its usage (`volume.inspect`).
    async fn node_volume(
        &self,
        target: &TargetRow,
        name: &str,
    ) -> Result<ever_one_node_proto::volume::VolumeOnNode, TargetError> {
        let link = self.link(target).await?;
        let value = link
            .call(
                ever_one_node_proto::volume::VOLUME_INSPECT,
                json!({ "name": name }),
                read_key("volume"),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|e| TargetError::Transient(format!("the node's volume: {e}")))
    }
}
