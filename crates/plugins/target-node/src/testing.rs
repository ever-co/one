//! An in-process node for tests (feature `testing`): the agent's own `workloads` handlers on its
//! fake engine, behind a link that keeps a task journal by key as the agent's link runtime does,
//! and a target registry that links each target to its node.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{
    AgentChannel, AgentLink, AgentRole, IdempotencyKey, SingleUseToken, TargetDirectory,
    TargetDraft, TargetError, TargetRegistrar,
};
use ever_one_node_proto::command::{Command, Outcome};
use ever_one_node_proto::task::{TaskState, TaskStatus};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::CommandHandler;
use ever_one_runner_agent::workloads::{Apply, LogsRange, Observe, Workloads};
use serde_json::{Value, json};

/// The agent's image the in-process node's host tasks run from (spec 040 decision 27).
pub const TEST_AGENT_IMAGE: &str = "registry.ever.test/ever-one@sha256:abababababababababababababababababababababababababababababababab";

/// One node: the agent's handlers on a fake engine, and its task journal.
pub struct InProcessNode {
    engine: Arc<FakeEngine>,
    workloads: Arc<Workloads>,
    apply: Apply,
    observe: Observe,
    logs: LogsRange,
    /// The agent's volumes (spec 034 / H13).
    volumes: Arc<ever_one_runner_agent::volumes::Volumes>,
    /// The agent's edge over an in-memory proxy (spec H06).
    edge: Arc<ever_one_runner_agent::edge::Edge>,
    proxy: ever_one_edge_api::fake::FakeEdge,
    tasks: Mutex<BTreeMap<String, TaskStatus>>,
    /// One-off and system runs (spec 040), on the same fake engine.
    runs: Arc<ever_one_runner_agent::runs::Runs>,
    connected: AtomicBool,
    applies: Mutex<u32>,
}

impl std::fmt::Debug for InProcessNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessNode").finish_non_exhaustive()
    }
}

/// An agent handler's answer as the link gives it.
fn answered(outcome: Outcome) -> Result<Value, TargetError> {
    match outcome {
        Outcome::Ok { value } => Ok(value),
        Outcome::Error { message, .. } => Err(TargetError::Invalid(message)),
        Outcome::Accepted { .. } => Err(TargetError::Transient("accepted".into())),
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn command(name: &str, payload: Value, key: &IdempotencyKey) -> Command {
    Command {
        id: format!("cmd_{}", ulid::Ulid::new()),
        key: key.as_str().to_owned(),
        name: name.to_owned(),
        payload,
        expires_at_ms: None,
        principal: None,
        plan: None,
        sig: None,
    }
}

impl InProcessNode {
    /// A linked node with an empty engine.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let engine = Arc::new(FakeEngine::new());
        let volumes = Arc::new(ever_one_runner_agent::volumes::Volumes::new(
            engine.clone() as Arc<dyn ever_one_runner_agent::engine::Engine>,
            "/nonexistent-host-root",
        ));
        // The processes' files go to a scratch directory the mount table calls a tmpfs, as the
        // agent's would be.
        let files = std::env::temp_dir().join(format!("ever-one-node-files-{}", ulid::Ulid::new()));
        let table = format!("tmpfs {} tmpfs rw,nosuid 0 0\n", files.display());
        let workloads = Arc::new(
            Workloads::new(engine.clone(), None)
                .with_drain(std::time::Duration::ZERO)
                .with_files_dir(files, Some(table)),
        );
        let proxy = ever_one_edge_api::fake::FakeEdge::new();
        let edge = Arc::new(ever_one_runner_agent::edge::Edge::new(
            Arc::new(proxy.clone()),
            workloads.clone(),
            None,
        ));
        // Host tasks as the container packaging runs them: a helper of the agent's image (spec
        // 040 decision 27), which the fake engine plays.
        let runs = ever_one_runner_agent::runs::Runs::new(workloads.clone(), None)
            .with_poll(std::time::Duration::from_millis(20))
            .with_host("/host".into(), Some(TEST_AGENT_IMAGE.to_owned()));
        Arc::new(Self {
            engine,
            edge,
            proxy,
            runs,
            workloads: workloads.clone(),
            apply: Apply(workloads.clone()),
            logs: LogsRange(workloads.clone()),
            volumes,
            observe: Observe(workloads),
            tasks: Mutex::new(BTreeMap::new()),
            connected: AtomicBool::new(true),
            applies: Mutex::new(0),
        })
    }

    /// Its engine.
    #[must_use]
    pub const fn engine(&self) -> &Arc<FakeEngine> {
        &self.engine
    }

    /// What the node's edge serves now (its proxy's state), if anything.
    #[must_use]
    pub fn edge_state(&self) -> Option<ever_one_edge_api::EdgeState> {
        use ever_one_edge_api::EdgeProvider as _;
        futures_lite_block(self.proxy.served())
    }

    #[cfg(test)]
    pub(crate) fn edge(&self) -> &ever_one_runner_agent::edge::Edge {
        &self.edge
    }

    /// Asks the node's edge to switch upstreams after readiness changed (the agent's refresh).
    pub async fn refresh_edge(&self) {
        let _ = self.workloads.supervise(0, true).await;
        let _ = self.edge.refresh().await;
    }

    /// Links or unlinks the node; what runs keeps running.
    pub fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::SeqCst);
    }

    /// The scheduled jobs the node holds (spec 040), each as suspended as it is now.
    pub async fn jobs(&self) -> Vec<ever_one_node_proto::job::JobSpec> {
        self.workloads.jobs().await
    }

    /// How many applies the node has run (replays not counted).
    #[must_use]
    pub fn applies(&self) -> u32 {
        *lock(&self.applies)
    }

    async fn run_apply(&self, payload: Value, key: &IdempotencyKey) {
        *lock(&self.applies) += 1;
        let outcome = self.apply.handle(&command("apply", payload, key)).await;
        let mut status = TaskStatus::not_started(key.as_str());
        "apply".clone_into(&mut status.command);
        match outcome {
            Outcome::Ok { value } => {
                status.state = TaskState::Succeeded;
                status.result = value;
            }
            Outcome::Error {
                message, failure, ..
            } => {
                status.state = TaskState::Failed;
                status.error = Some(message);
                status.failure = failure;
            }
            Outcome::Accepted { task } => status = task,
        }
        lock(&self.tasks).insert(key.as_str().to_owned(), status);
    }
}

#[async_trait]
impl AgentChannel for InProcessNode {
    fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    async fn call(
        &self,
        name: &str,
        payload: Value,
        key: IdempotencyKey,
    ) -> Result<Value, TargetError> {
        if !self.connected() {
            return Err(TargetError::Unreachable("the node is not linked".into()));
        }
        match name {
            "observe" => {
                // The node's supervisor runs every second; here it runs before each look.
                let _ = self.workloads.supervise(0, true).await;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                let _ = self.workloads.advance(now_ms).await;
                match self.observe.handle(&command(name, payload, &key)).await {
                    Outcome::Ok { value } => Ok(value),
                    other => Err(TargetError::Transient(format!("{other:?}"))),
                }
            }
            "logs.range" => match self.logs.handle(&command(name, payload, &key)).await {
                Outcome::Ok { value } => Ok(value),
                other => Err(TargetError::Transient(format!("{other:?}"))),
            },
            "task.status" => {
                let asked = payload["key"].as_str().unwrap_or_default().to_owned();
                let status = lock(&self.tasks)
                    .get(&asked)
                    .cloned()
                    .unwrap_or_else(|| TaskStatus::not_started(&asked));
                serde_json::to_value(status).map_err(|e| TargetError::Transient(e.to_string()))
            }
            "task.clean" => {
                let asked = payload["key"].as_str().unwrap_or_default().to_owned();
                lock(&self.tasks).remove(&asked);
                Ok(json!({ "key": asked, "cleaned": true }))
            }
            // A task: a key the journal holds is answered from it; a new key runs, and the first
            // answer is "accepted", which the platform's link reads as still running.
            "apply" => {
                let known = lock(&self.tasks).contains_key(key.as_str());
                if !known {
                    self.run_apply(payload, &key).await;
                }
                Err(TargetError::Transient("still running".into()))
            }
            "edge.apply" => {
                let handler = ever_one_runner_agent::edge::EdgeApply(self.edge.clone());
                answered(handler.handle(&command(name, payload, &key)).await)
            }
            // Runs (spec 040): the agent's own handlers.
            "run.start" | "run.status" | "run.cancel" => {
                let command = command(name, payload, &key);
                let outcome = match name {
                    "run.start" => {
                        ever_one_runner_agent::runs::RunStartHandler(self.runs.clone())
                            .handle(&command)
                            .await
                    }
                    "run.status" => {
                        ever_one_runner_agent::runs::RunStatusHandler(self.runs.clone())
                            .handle(&command)
                            .await
                    }
                    _ => {
                        ever_one_runner_agent::runs::RunCancelHandler(self.runs.clone())
                            .handle(&command)
                            .await
                    }
                };
                answered(outcome)
            }
            // Suspended jobs between applies (spec 040 decision 24): the agent's own handler.
            "jobs.suspend" => {
                let handler = ever_one_runner_agent::workloads::SuspendJobs(self.workloads.clone());
                answered(handler.handle(&command(name, payload, &key)).await)
            }
            // A server's built-in tasks (spec 040 decision 26): the agent's own handler, its host
            // the test's (an updates check finds no `apt` on most build machines: skipped).
            "server.task" => {
                let handler = ever_one_runner_agent::server_tasks::ServerTaskHandler(
                    ever_one_runner_agent::server_tasks::ServerTasks::new(
                        self.workloads.clone(),
                        "/".into(),
                    ),
                );
                answered(handler.handle(&command(name, payload, &key)).await)
            }
            // Answers at once; the pulls go on in the background (spec 026 / H05).
            "images.prepull" => {
                let handler =
                    ever_one_runner_agent::workloads::ImagesPrepull(self.workloads.clone());
                answered(handler.handle(&command(name, payload, &key)).await)
            }
            // Volumes (spec 034 / H13): the agent's own handlers.
            name if ever_one_node_proto::volume::COMMANDS.contains(&name) => {
                let handler = ever_one_runner_agent::volumes::VolumeCommand::new(
                    self.volumes.clone(),
                    ever_one_node_proto::volume::COMMANDS
                        .into_iter()
                        .find(|c| *c == name)
                        .unwrap_or_default(),
                );
                answered(handler.handle(&command(name, payload, &key)).await)
            }
            other => Err(TargetError::Unsupported(other.to_owned())),
        }
    }
}

/// Runs a future that never waits (the in-memory proxy's state) to its end.
fn futures_lite_block<F: std::future::Future>(f: F) -> F::Output {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let std::task::Poll::Ready(out) = f.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

/// Target ids to their nodes.
#[derive(Debug, Default)]
pub struct Nodes(Mutex<BTreeMap<String, Arc<InProcessNode>>>);

impl Nodes {
    /// No node yet.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A new node for `target`.
    pub fn add(&self, target: &str) -> Arc<InProcessNode> {
        let node = InProcessNode::new();
        lock(&self.0).insert(target.to_owned(), node.clone());
        node
    }

    /// The node of `target`.
    #[must_use]
    pub fn get(&self, target: &str) -> Option<Arc<InProcessNode>> {
        lock(&self.0).get(target).cloned()
    }

    /// A target directory whose links are these nodes.
    ///
    /// # Panics
    /// Never: a fresh root copy always installs.
    #[must_use]
    #[allow(
        clippy::expect_used,
        reason = "test support: a fresh root copy always installs (only a plugin's bound copy is refused)"
    )]
    pub fn directory(self: &Arc<Self>) -> TargetDirectory {
        let directory = TargetDirectory::new();
        directory
            .install(self.clone())
            .expect("a fresh root copy installs");
        directory
    }
}

#[async_trait]
impl TargetRegistrar for Nodes {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Err(OneError::NotConfigured("in-process nodes".into()))
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Err(OneError::NotConfigured("in-process nodes".into()))
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        Err(OneError::NotConfigured("in-process nodes".into()))
    }

    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        Ok(self.get(target).map(|n| n as AgentLink))
    }
}
