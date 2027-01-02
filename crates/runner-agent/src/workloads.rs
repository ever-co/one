//! The node runtime's reconcile (spec 026 / H05 decisions 4–7): `apply` takes the full desired
//! state, plans against the engine, and makes the engine hold it; `observe` answers what runs.
//!
//! - **Only managed objects** (`ever.managed=true`) are ever stopped, removed or counted. The
//!   person's own containers and networks are listed by the engine and left alone (A-H05-6).
//! - **Generations**: an `apply` older than the last one applied is refused; what was applied is
//!   kept in the node's desired state, `<state>/desired.json` (A-H05-7; H04 decision 12).
//! - **Offline** (H04): [`Workloads::reconcile`] holds what was last applied while nobody asks, and
//!   keeps what it corrected as drift.
//! - **One network per project-environment**, created with the `ever.*` labels, removed when no
//!   process uses it; containers join only their own (decision 5, A-H05-12).
//! - A replica whose spec changed (image, release, environment) has a new name, so it is created
//!   anew and the old one removed: names carry the release.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Failure, Outcome};
use ever_one_node_proto::job::{JobSpec, JobsSuspend};
use ever_one_node_proto::runtime::{
    CERTIFICATE_VALUE, CertificateAnswer, CertificateAsk, FileCertificate, FileSpec, LABEL_SPEC,
    PREPULL_MAX, PULLED_AHEAD_FOR_MS, Prepull, PrepullAnswer, RolloutStatus, SECRET_VALUE,
    SecretAnswer, SecretAsk, SecretKind, SecretOnNode, Strategy, by_digest,
};
use ever_one_node_proto::runtime::{
    Drift, LABEL_APP_NETWORK, LABEL_ENVIRONMENT, LABEL_PROCESS, LABEL_PROJECT, LABEL_RELEASE,
    LABEL_REPLICA, LABEL_RESOURCE, LABEL_ROOT, LABEL_TEMPLATE, LABEL_WORKSPACE, LogCursor,
    LogRange, MANAGED, NodeLogLine, NodeObserved, NodePlan, NodeState, ObservedContainer,
    ProcessSpec, Restart, WorkloadsObserved, name_hash, scope_key,
};
use serde_json::json;
use tokio::sync::Mutex;

use ever_one_node_proto::volume::{VolumeCreate, VolumePart};

use crate::desired::DesiredStore;
use crate::engine::{Container, ContainerSpec, Engine, EngineError, LABEL_SCRATCH};
use crate::link::{CommandHandler, TaskContext};

/// Why an `apply` was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// An older generation than the last applied (decision 7).
    #[error("generation {got} is older than {last}, the last one applied")]
    Stale {
        /// What was asked.
        got: u64,
        /// The last applied.
        last: u64,
    },
    /// A process of a scoped state is outside its scope.
    #[error("`{0}` is outside the state's scope")]
    OutOfScope(String),
    /// The engine failed; what was done before stays.
    #[error("{0}")]
    Engine(#[from] EngineError),
    /// A secret or a file a process needs could not be had: One refused or did not answer, or the
    /// files' directory is not on a tmpfs. Nothing of the process started.
    #[error("{0}")]
    Secret(String),
    /// A volume of the state could not be had (spec 034 / H13): its name is not One's, the
    /// engine holds another volume of that name, or a process mounts a volume the state does
    /// not hold. Nothing that mounts it started.
    #[error("{0}")]
    Volume(String),
    /// A job of the state cannot fire (spec 040 / H19): it names no process of the state, or its
    /// schedule or zone is refused. Nothing of the state was applied.
    #[error("{0}")]
    Job(String),
    /// Two processes would take one container name (spec 026 / H05 decision 5: a resource id
    /// belongs to one environment): two of the state, or one of a scoped state and one another
    /// scope holds. Nothing of the state was applied.
    #[error("{0}")]
    Names(String),
}

/// Whether the process key `key` (`<resource>/<process>` or `<environment>/<resource>/<process>`)
/// names `p`.
fn named(p: &ProcessSpec, key: &str) -> bool {
    p.key() == key || format!("{}/{}", p.scope(), p.process) == key
}

/// Whether a container or network with `labels` is One's (made by the agent for One's workloads).
#[must_use]
pub fn managed(labels: &BTreeMap<String, String>) -> bool {
    labels.get(MANAGED).is_some_and(|v| v == "true")
}

/// What the runtime keeps in the node's desired state (`<state>/desired.json`, H04 decision 12,
/// through [`DesiredStore`]: 0600, and a document with a secret value in it is refused): the
/// generations applied, the processes they asked for, and the drift corrected since.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct Kept {
    /// The last generation of a whole-node apply.
    #[serde(default)]
    generation: u64,
    /// The last generation per scope, since the last whole-node apply.
    #[serde(default)]
    scopes: BTreeMap<String, u64>,
    /// The processes last applied, every scope.
    #[serde(default)]
    desired: Vec<ProcessSpec>,
    /// What the reconcile corrected on its own, newest last.
    #[serde(default)]
    drift: Vec<Drift>,
    /// The images to keep through a prune, per scope (`""` for a whole-node apply's).
    #[serde(default)]
    keep: BTreeMap<String, Vec<String>>,
    /// Every image an apply named (run or kept) or a pre-pull pulled: the only ones a prune may
    /// remove, so a person's own images on their host are never touched.
    #[serde(default)]
    images: BTreeSet<String>,
    /// Images pulled ahead of a rollout (decision 19), each with when a prune may take it again (ms
    /// since the epoch) if no apply names it by then.
    #[serde(default)]
    ahead: BTreeMap<String, u64>,
    /// Each process's replacement, by `<environment>/<resource>/<process>`.
    #[serde(default)]
    rollouts: BTreeMap<String, RolloutStatus>,
    /// The volumes each scope's last state asked for (`""` for a whole-node apply's), so
    /// `observe` says which of them the node holds (spec 034 / H13). Never a reason to delete.
    #[serde(default)]
    volumes: BTreeMap<String, Vec<VolumeCreate>>,
    /// The inline volumes (a tmpfs) each scope's last state named, echoed by `observe`.
    #[serde(default)]
    inline_volumes: BTreeMap<String, Vec<VolumePart>>,
    /// The scheduled jobs last applied, every scope (spec 040 / H19): the scheduler fires them.
    /// Plain values only, as the state sends them.
    #[serde(default)]
    jobs: Vec<JobSpec>,
    /// The suspensions sent since their scope's last apply (spec 040 / H19 decision 24): each
    /// holds over its scope's jobs until an apply of a newer generation carries the set itself.
    #[serde(default)]
    suspensions: BTreeMap<String, Suspension>,
}

/// Which jobs of a scope a `jobs.suspend` suspended, as of when.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Suspension {
    /// In the units of an apply's generation.
    as_of: u64,
    jobs: BTreeSet<String>,
}

fn rollout_key(p: &ProcessSpec) -> String {
    format!("{}/{}", p.scope(), p.process)
}

/// How many drift records are kept.
pub const DRIFT_KEPT: usize = 50;

/// How often the reconcile runs on its own.
pub const RECONCILE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Kept {
    /// The generation an apply covering `scope` must not go below.
    fn floor(&self, scope: Option<&[String]>) -> u64 {
        let scoped = match scope {
            Some(keys) => keys.iter().filter_map(|k| self.scopes.get(k)).max(),
            None => self.scopes.values().max(),
        };
        self.generation.max(scoped.copied().unwrap_or(0))
    }

    /// Drops the suspensions an apply newer than them replaced, and holds the others over their
    /// scope's jobs.
    fn hold_suspensions(&mut self) {
        let floors: BTreeMap<String, u64> = self
            .suspensions
            .keys()
            .map(|k| (k.clone(), self.floor(Some(std::slice::from_ref(k)))))
            .collect();
        self.suspensions
            .retain(|scope, s| s.as_of >= floors.get(scope).copied().unwrap_or(0));
        for job in &mut self.jobs {
            if let Some(s) = self.suspensions.get(&job.scope()) {
                job.suspended = s.jobs.contains(&job.name);
            }
        }
    }
}

/// The node runtime: the engine, and what was last applied.
pub struct Workloads {
    engine: Arc<dyn Engine>,
    store: DesiredStore,
    /// What was applied; applies run one at a time under it.
    kept: Mutex<Kept>,
    /// What the probes found, per container name (in memory: a restarted agent probes again).
    health: std::sync::Mutex<BTreeMap<String, Health>>,
    /// The hash last pushed per workload (decision 12a).
    pushed: std::sync::Mutex<BTreeMap<String, String>>,
    /// How long a replaced replica is drained before it stops when the edge cannot say what it
    /// still serves (capped by its grace); with the edge's count, how long the edge takes to stop
    /// sending to it (at most [`EDGE_SWITCH`]).
    drain: std::time::Duration,
    /// The edge's in-flight counts, once the node has an edge (decision 13).
    in_flight: std::sync::Mutex<Option<Arc<dyn InFlight>>>,
    /// Asks One for pull credentials (decision 19), once the link's runtime exists.
    asker: std::sync::Mutex<Option<Arc<dyn crate::link::Asker>>>,
    /// The images a pre-pull is pulling now (a second ask for one starts no second pull).
    pulling_ahead: std::sync::Mutex<BTreeSet<String>>,
    /// Secret values fetched for the processes (spec 025 decision 12), in memory only, so the
    /// offline reconcile can start a replica again without One.
    secret_values: std::sync::Mutex<BTreeMap<SecretKey, String>>,
    /// Certificates delivered into process files (spec H06 decision 10c), by host:
    /// the chain and the key, in memory only, so a replica started later gets them at once.
    delivered: std::sync::Mutex<BTreeMap<String, (String, String)>>,
    /// Where the processes' files are written, one directory per container: a tmpfs, never the
    /// node's disk.
    files_dir: std::path::PathBuf,
    /// How the node sees the host for bind volumes (spec 034 / H13): its root and own places.
    host: crate::bind::HostPaths,
    /// The `image` driver, where the agent runs the volume helper (spec 034 / H13).
    images: Option<Arc<crate::volumes::image::ImageDriver>>,
    /// The mount table that proves `files_dir` is a tmpfs (`None`: `/proc/mounts`).
    mounts: Option<String>,
    /// `files_dir` when it is a scratch directory of this runtime's own (an agent inside another
    /// process): removed when the runtime goes.
    scratch: Option<crate::scratch::ScratchDir>,
    /// Held while a container takes an address on a One network outside an apply (a run), and
    /// while an apply moves a running replica off its network and back (spec 026 / H05 decision
    /// 5), so no container of this agent takes the address the replica comes back to.
    addresses: Mutex<()>,
}

/// A secret value's key: resource, process, kind, release and the variable's name (or the
/// file's path).
type SecretKey = (String, String, SecretKind, String, String);

/// What the edge says about the requests a replica still serves (decision 13: a drained replica
/// stops once none is in flight, or when its grace ends).
#[async_trait]
pub trait InFlight: Send + Sync {
    /// Requests in flight to the upstreams at `ip` now; `None` when the edge cannot tell.
    async fn in_flight(&self, ip: &str) -> Option<u64>;
}

/// How long the edge takes to stop sending to a replica taken out of its upstreams: one refresh
/// ([`crate::edge::REFRESH_EVERY`]) and a margin.
pub const EDGE_SWITCH: std::time::Duration = std::time::Duration::from_secs(3);

/// Restarts after which a new replica that is not ready is in a crash loop (the `node`
/// adapter's degraded threshold).
pub const CRASH_LOOP_RESTARTS: u32 = 3;

/// The log lines a failed rollout quotes, and their length at most.
const EVIDENCE_LINES: u32 = 5;
const EVIDENCE_MAX: usize = 600;

/// How often a drain asks the edge for its in-flight count.
const IN_FLIGHT_EVERY: std::time::Duration = std::time::Duration::from_millis(200);

/// One container's probe results.
#[derive(Debug, Clone, Default)]
struct Health {
    /// It passed its readiness probe last, and has not failed it `failure_threshold` times since.
    ready: bool,
    /// Consecutive readiness failures.
    failures: u32,
    /// When readiness was last checked (ms).
    checked_ms: u64,
    /// Consecutive liveness failures.
    live_failures: u32,
    /// When liveness was last checked (ms).
    live_checked_ms: u64,
    /// Restarts after a failed liveness probe.
    restarts: u32,
    /// Out of the edge's upstreams, about to stop (a replaced replica).
    draining: bool,
    /// Since when it has been ready (ms), for `min_ready_s`.
    ready_since_ms: Option<u64>,
}

/// How often the supervisor looks.
pub const SUPERVISE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// How often every workload's observation is pushed, changed or not (decision 12a).
pub const SNAPSHOT_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether a probe of `period_s` is due, last run at `last_ms`.
const fn due(period_s: u32, last_ms: u64, now_ms: u64, force: bool) -> bool {
    force || last_ms == 0 || now_ms.saturating_sub(last_ms) >= period_s as u64 * 1000
}

/// Whether `scope` covers the object labelled `labels` (no scope: everything).
fn covers(scope: Option<&[String]>, labels: &BTreeMap<String, String>) -> bool {
    scope.is_none_or(|keys| {
        let key = scope_key(
            labels.get(LABEL_ENVIRONMENT).map_or("", String::as_str),
            labels.get(LABEL_RESOURCE).map_or("", String::as_str),
        );
        keys.contains(&key)
    })
}

/// Every network process `p` joins: its environment's and, beside a helper with a port, its app's
/// own network, or that alone for the helper (spec 089 / H68 decision 12).
fn joined(p: &ProcessSpec) -> impl Iterator<Item = String> {
    p.networks().into_iter()
}

/// The networks a container of `p` joins besides the one it is created on, each by its names
/// there.
fn joins(p: &ProcessSpec, alias: Option<&str>) -> Vec<crate::engine::Join> {
    p.networks()
        .into_iter()
        .skip(1)
        .map(|n| crate::engine::Join {
            aliases: alias.map_or_else(|| aliases_on(p, &n), |a| vec![a.to_owned()]),
            network: n,
        })
        .collect()
}

/// The names process `p`'s containers are reached by on `network`: the process's name, and on its
/// app's own network its [`ProcessSpec::app_aliases`] too (spec 089 / H68 decision 12).
fn aliases_on(p: &ProcessSpec, network: &str) -> Vec<String> {
    let mut names = vec![p.process.clone()];
    if p.app_network().as_deref() == Some(network) {
        names.extend(p.app_aliases.iter().cloned());
    }
    names
}

fn in_scope(scope: Option<&[String]>, process: &ProcessSpec) -> bool {
    scope.is_none_or(|keys| keys.contains(&process.scope()))
}

/// Why `desired` cannot be applied by its names, if it cannot (spec 026 / H05 decision 5): a
/// container name two of its processes would take, or one of them and one of `kept` that another
/// scope holds (outside a scoped state's scope; a whole state replaces them all).
fn name_taken(desired: &NodeState, kept: &[ProcessSpec]) -> Option<String> {
    let scope = desired.scope.as_deref();
    let mut taken: BTreeMap<String, &ProcessSpec> = kept
        .iter()
        .filter(|p| scope.is_some() && !in_scope(scope, p))
        .flat_map(|p| (0..p.replicas).map(move |r| (p.container_name(r), p)))
        .collect();
    for p in &desired.processes {
        for replica in 0..p.replicas {
            let name = p.container_name(replica);
            if let Some(other) = taken.insert(name.clone(), p) {
                return Some(format!(
                    "`{name}` would name a replica of `{}/{}` and one of `{}/{}`: two processes \
                     on a server cannot take one container name",
                    other.scope(),
                    other.process,
                    p.scope(),
                    p.process
                ));
            }
        }
    }
    None
}

/// Why `job` cannot fire on this node, if it cannot: what [`JobSpec::problems`] says, a process
/// the state does not run for its workload, a schedule or zone the schedule contract refuses.
fn job_problem(job: &JobSpec, processes: &[ProcessSpec]) -> Option<String> {
    if let Some(problem) = job.problems().into_iter().next() {
        return Some(problem);
    }
    if !processes
        .iter()
        .any(|p| p.scope() == job.scope() && p.process == job.process)
    {
        return Some(format!(
            "job `{}`: the state runs no process `{}` for its workload",
            job.key(),
            job.process
        ));
    }
    if let Err(e) = ever_one_schedule_api::Cron::parse(&job.cron) {
        return Some(format!("job `{}`: {e}", job.key()));
    }
    if let Some(zone) = &job.timezone
        && let Err(e) = ever_one_schedule_api::Zone::parse(zone)
    {
        return Some(format!("job `{}`: {e}", job.key()));
    }
    None
}

/// Whether `c` has scratch disk One gave it (spec 034 / H13): its anonymous volumes go with it.
fn has_scratch(c: &Container) -> bool {
    c.labels.get(LABEL_SCRATCH).is_some_and(|v| v == "true")
}

/// Removes the stopped container `c`, with its scratch disk when it has one; any other
/// container's anonymous volumes stay, as before.
async fn remove(engine: &dyn Engine, c: &Container) -> Result<(), EngineError> {
    if has_scratch(c) {
        engine.remove_with_scratch(&c.id).await
    } else {
        engine.remove(&c.id).await
    }
}

impl Workloads {
    /// The runtime over `engine`, keeping what it applied under `state_dir`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, state_dir: Option<&std::path::Path>) -> Self {
        let store = DesiredStore::at(state_dir);
        let kept = store
            .load()
            .and_then(|v| serde_json::from_value::<Kept>(v).ok())
            .unwrap_or_default();
        Self {
            engine,
            store,
            kept: Mutex::new(kept),
            health: std::sync::Mutex::new(BTreeMap::new()),
            pushed: std::sync::Mutex::new(BTreeMap::new()),
            drain: std::time::Duration::from_secs(5),
            in_flight: std::sync::Mutex::new(None),
            asker: std::sync::Mutex::new(None),
            pulling_ahead: std::sync::Mutex::new(BTreeSet::new()),
            secret_values: std::sync::Mutex::new(BTreeMap::new()),
            delivered: std::sync::Mutex::new(BTreeMap::new()),
            files_dir: std::path::PathBuf::from(crate::desired::SECRETS_DIR),
            host: crate::bind::HostPaths::default(),
            images: None,
            mounts: None,
            scratch: None,
            addresses: Mutex::new(()),
        }
    }

    /// The same runtime checking bind volumes' host paths as `host` sees the host (spec 034 /
    /// H13): the host root of the container packaging, and the agent's own places.
    #[must_use]
    pub fn with_host(mut self, host: crate::bind::HostPaths) -> Self {
        self.host = host;
        self
    }

    /// The same runtime with the `image` driver (spec 034 / H13): its volumes are created
    /// through the volume helper, and a container starts on one only once the driver opened it.
    #[must_use]
    pub fn with_images(mut self, images: Arc<crate::volumes::image::ImageDriver>) -> Self {
        self.images = Some(images);
        self
    }

    /// The same runtime writing the processes' files under `dir`, which `mounts` (a mount table
    /// as `/proc/mounts` prints it; `None` reads that) must show on a tmpfs (tests use a scratch
    /// directory).
    #[must_use]
    pub fn with_files_dir(
        mut self,
        dir: impl Into<std::path::PathBuf>,
        mounts: Option<String>,
    ) -> Self {
        self.files_dir = dir.into();
        self.mounts = mounts;
        self
    }

    /// The same runtime writing the processes' files under a scratch directory of its own that
    /// stands in for the node's tmpfs (an agent inside another process, tests), removed with
    /// everything in it when the runtime goes.
    #[must_use]
    pub fn with_scratch_files(mut self) -> Self {
        let dir = crate::scratch::ScratchDir::new("ever-one-files");
        self.mounts = Some(format!(
            "tmpfs {} tmpfs rw,nosuid 0 0\n",
            dir.path().display()
        ));
        self.files_dir = dir.path().to_path_buf();
        self.scratch = Some(dir);
        self
    }

    /// Asks One for pull credentials through `asker` from now on (decision 19).
    pub fn set_asker(&self, asker: Arc<dyn crate::link::Asker>) {
        *self
            .asker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(asker);
    }

    /// Pulls `p`'s image when the engine does not hold it, with a credential One mints for this
    /// pull when the image's registry is one of the workspace's (decision 19): asked just in
    /// time, presented to the engine, never written. Without a link, an older One or no registry
    /// there, the image is pulled as public.
    async fn pull(&self, p: &ProcessSpec) -> Result<(), EngineError> {
        self.pull_image(&p.workspace, &p.resource, &p.image).await
    }

    /// Pulls `image` of `resource` in `workspace` when the engine does not hold it, as
    /// [`Self::pull`] says.
    async fn pull_image(
        &self,
        workspace: &str,
        resource: &str,
        image: &str,
    ) -> Result<(), EngineError> {
        if self.engine.has_image(image).await {
            return Ok(());
        }
        let asker = self
            .asker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut auth = None;
        if let Some(asker) = asker {
            let ask = ever_one_node_proto::runtime::PullAsk {
                workspace: workspace.to_owned(),
                resource: resource.to_owned(),
                image: image.to_owned(),
            };
            match asker
                .ask(
                    ever_one_node_proto::runtime::REGISTRY_PULL,
                    serde_json::to_value(&ask).unwrap_or_default(),
                )
                .await
            {
                Ok(value) => {
                    auth = serde_json::from_value::<
                        Option<ever_one_node_proto::runtime::PullCredential>,
                    >(value)
                    .ok()
                    .flatten()
                    .map(|c| crate::engine::PullAuth {
                        registry: c.registry,
                        username: c.username,
                        secret: c.secret,
                    });
                }
                Err(e) => {
                    tracing::info!(image = %image, error = %e, "workloads: pulling without a credential");
                }
            }
        }
        self.engine.pull_with(image, auth.as_ref()).await
    }

    /// Pulls a release's images before its rollout (decision 19): answers at once with what it
    /// starts pulling, what the node holds and what it refuses (not by digest), and pulls in the
    /// background, one image after the other, each as an apply would. An image pulled ahead is the
    /// node's own (a prune may remove it) but is kept through a prune for [`PULLED_AHEAD_FOR_MS`].
    /// An image already being pulled ahead is not pulled twice.
    pub async fn prepull(self: &Arc<Self>, ask: Prepull) -> PrepullAnswer {
        let Prepull {
            workspace,
            resource,
            images,
        } = ask;
        let mut answer = PrepullAnswer::default();
        let mut start = Vec::new();
        for image in images.into_iter().collect::<BTreeSet<_>>() {
            if !by_digest(&image) {
                answer.refused.push(image);
            } else if self.engine.has_image(&image).await {
                answer.held.push(image);
            } else {
                if self
                    .pulling_ahead
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(image.clone())
                {
                    start.push(image.clone());
                }
                answer.pulling.push(image);
            }
        }
        if !start.is_empty() {
            let me = Arc::clone(self);
            tokio::spawn(async move { me.pull_ahead(&workspace, &resource, start).await });
        }
        answer
    }

    /// The pulls of a pre-pull, one after the other.
    async fn pull_ahead(&self, workspace: &str, resource: &str, images: Vec<String>) {
        for image in images {
            let pulled = self.pull_image(workspace, resource, &image).await;
            self.pulling_ahead
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&image);
            match pulled {
                Ok(()) => {
                    let mut kept = self.kept.lock().await;
                    kept.images.insert(image.clone());
                    kept.ahead.insert(image, now_ms() + PULLED_AHEAD_FOR_MS);
                    self.keep(&kept);
                }
                Err(e) => {
                    tracing::info!(image = %image, error = %e, "workloads: an image was not pulled ahead");
                }
            }
        }
    }

    /// Drains replaced replicas by the edge's in-flight count from now on.
    pub fn set_in_flight(&self, source: Arc<dyn InFlight>) {
        *self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(source);
    }

    /// The same runtime draining replaced replicas for `drain` (tests use none).
    #[must_use]
    pub fn with_drain(mut self, drain: std::time::Duration) -> Self {
        self.drain = drain;
        self
    }

    /// What applying `desired` would change now.
    ///
    /// # Errors
    /// The engine's.
    pub async fn plan(&self, desired: &NodeState) -> Result<NodePlan, EngineError> {
        let kept = self.kept.lock().await;
        self.plan_from(desired, &kept).await
    }

    async fn plan_from(&self, desired: &NodeState, kept: &Kept) -> Result<NodePlan, EngineError> {
        let scope = desired.scope.as_deref();
        let containers = self.engine.containers().await?;
        let networks = self.engine.networks().await?;
        let held: BTreeSet<String> = containers
            .iter()
            .filter(|c| managed(&c.labels) && covers(scope, &c.labels))
            .map(|c| c.name.clone())
            .collect();
        // Decisions 13-14: a process replaced while ready replicas of an earlier definition
        // serve rolls (its old replicas stay until new ones are ready, its new ones start at
        // most `max_surge` above the count); otherwise every replica is created at once and the
        // rest goes. A replica being drained is left to its drain.
        let mut wanted = BTreeSet::new();
        let mut serving = BTreeSet::new();
        for p in &desired.processes {
            let replicas: Vec<String> = (0..p.replicas).map(|r| p.container_name(r)).collect();
            // Decision 17: a process waits for the ones it depends on (the supervisor tick starts
            // it once they are up); what of it runs already stays.
            if !self.deps_ready(p, &desired.processes, &containers) {
                wanted.extend(replicas.into_iter().filter(|n| held.contains(n)));
                continue;
            }
            let old: Vec<&Container> = containers
                .iter()
                .filter(|c| self.of_process(c, p) && !p.is_current(c))
                .collect();
            serving.extend(
                old.iter()
                    .filter(|c| self.health_of(&c.name).draining)
                    .map(|c| c.name.clone()),
            );
            let old_ready: Vec<&&Container> =
                old.iter().filter(|c| self.is_ready_now(c, p)).collect();
            // Decision 16: a definition whose rollout failed starts nothing new until it is
            // applied again; the earlier one keeps serving beside the new replicas that are ready.
            let failed = kept.rollouts.get(&rollout_key(p)).is_some_and(|r| {
                r.state == RolloutStatus::FAILED
                    && r.template == p.template.as_deref().unwrap_or_default()
            });
            if failed && !old_ready.is_empty() {
                wanted.extend(replicas.into_iter().filter(|n| {
                    containers
                        .iter()
                        .any(|c| &c.name == n && self.is_ready_now(c, p))
                }));
                serving.extend(old_ready.iter().map(|c| c.name.clone()));
                continue;
            }
            let rolling = !old_ready.is_empty()
                && p.rollout.unwrap_or_default().strategy == Strategy::Rolling;
            if !rolling {
                wanted.extend(replicas);
                continue;
            }
            let surge = p.rollout.unwrap_or_default().surge();
            let present = replicas.iter().filter(|n| held.contains(*n)).count();
            let room = (p.replicas + surge)
                .saturating_sub(u32::try_from(present + old_ready.len()).unwrap_or(u32::MAX));
            let mut start = room as usize;
            for name in replicas {
                if held.contains(&name) {
                    wanted.insert(name);
                } else if start > 0 {
                    start -= 1;
                    wanted.insert(name);
                }
            }
            serving.extend(old_ready.iter().map(|c| c.name.clone()));
        }
        let asked: BTreeSet<String> = desired
            .networks
            .iter()
            .map(|n| n.name.clone())
            .chain(desired.processes.iter().flat_map(joined))
            .collect();
        // A network stays while anything uses it: what is asked, and what runs outside the
        // scope.
        let used: BTreeSet<String> = asked
            .iter()
            .cloned()
            .chain(
                kept.desired
                    .iter()
                    .filter(|p| scope.is_some() && !in_scope(scope, p))
                    .flat_map(joined),
            )
            .collect();
        let present: BTreeSet<String> = networks.iter().map(|n| n.name.clone()).collect();
        Ok(NodePlan {
            create: wanted.difference(&held).cloned().collect(),
            remove: held
                .difference(&wanted)
                .filter(|n| !serving.contains(*n))
                .cloned()
                .collect(),
            keep: held
                .iter()
                .filter(|n| wanted.contains(*n) || serving.contains(*n))
                .cloned()
                .collect(),
            networks_create: asked.difference(&present).cloned().collect(),
            networks_remove: self.unused_networks(&networks, &used, scope, kept),
            ..NodePlan::default()
        })
    }

    /// The managed networks among `networks` that nothing `used` names, of `scope` (or the whole
    /// node): an apply removes them. An app's own network (spec 089 / H68 decision 12) is only
    /// ever made for the processes that join it: once none on the node does, whichever scope it
    /// was, it goes (once nothing is on it, see `apply`).
    fn unused_networks(
        &self,
        networks: &[crate::engine::Network],
        used: &BTreeSet<String>,
        scope: Option<&[String]>,
        kept: &Kept,
    ) -> Vec<String> {
        networks
            .iter()
            .filter(|n| managed(&n.labels) && !used.contains(&n.name))
            .filter(|n| {
                scope.is_none()
                    || n.labels.contains_key(LABEL_APP_NETWORK)
                    || self.network_of_scope(&n.name, scope, kept)
            })
            .map(|n| n.name.clone())
            .collect()
    }

    /// Connects each container of a process in `desired` to the networks the process joins that
    /// it is not on, by the process's name, and disconnects it from those of One it no longer
    /// joins, with no restart (spec 089 / H68 decision 12: a process joins or leaves its app's
    /// network, and a database made for the app is never replaced for it). A replica of an earlier
    /// definition still serving is moved too. The answer: the running ones that joined their app's
    /// network again by more names ([`Workloads::answer_by_app_names`]).
    async fn join_app_networks(
        &self,
        desired: &NodeState,
    ) -> Result<Vec<ever_one_node_proto::runtime::Rejoined>, ApplyError> {
        let scope = desired.scope.as_deref();
        let ours: BTreeSet<String> = self
            .engine
            .networks()
            .await?
            .into_iter()
            .filter(|n| managed(&n.labels))
            .map(|n| n.name)
            .collect();
        let containers = self.engine.containers().await?;
        let mut out = Vec::new();
        for c in containers
            .iter()
            .filter(|c| managed(&c.labels) && covers(scope, &c.labels))
        {
            let Some(p) = desired.processes.iter().find(|p| self.of_process(c, p)) else {
                continue;
            };
            if p.network == crate::engine::HOST_NETWORK || p.network == crate::engine::NO_NETWORK {
                continue;
            }
            out.extend(self.join_or_gone(c, p, &ours).await?);
        }
        Ok(out)
    }

    /// Container `c` of `p` on the networks `p` joins, and off those of One (`ours`) it does not
    /// join. None for a container that went since it was listed: an old replica is removed at the
    /// end of its drain while an apply runs, and then nothing of it is left to join.
    async fn join_or_gone(
        &self,
        c: &Container,
        p: &ProcessSpec,
        ours: &BTreeSet<String>,
    ) -> Result<Option<ever_one_node_proto::runtime::Rejoined>, ApplyError> {
        match self.join_networks_of(c, p, ours).await {
            // The network may be what the engine does not find, so look for the container.
            Err(ApplyError::Engine(EngineError::NotFound(what))) => {
                let listed = self.engine.containers().await?;
                if listed.iter().any(|other| other.id == c.id) {
                    Err(ApplyError::Engine(EngineError::NotFound(what)))
                } else {
                    Ok(None)
                }
            }
            other => other,
        }
    }

    /// See [`Workloads::join_or_gone`].
    async fn join_networks_of(
        &self,
        c: &Container,
        p: &ProcessSpec,
        ours: &BTreeSet<String>,
    ) -> Result<Option<ever_one_node_proto::runtime::Rejoined>, ApplyError> {
        let wanted: BTreeSet<String> = joined(p).collect();
        for network in wanted.iter().filter(|n| !c.networks.contains(*n)) {
            self.engine
                .connect(network, &c.id, &aliases_on(p, network))
                .await?;
        }
        for network in c
            .networks
            .iter()
            .filter(|n| ours.contains(*n) && !wanted.contains(*n))
        {
            self.engine.disconnect(network, &c.id).await?;
        }
        self.answer_by_app_names(c, p).await
    }

    /// Makes running container `c` of `p`, on its app's own network already, answer there by its
    /// process's more names ([`ProcessSpec::app_aliases`]) where it does not yet (spec 089 / H68
    /// decision 12: it joined before them, or by an agent that predates them). It leaves the
    /// network and joins it again by them, at its address, with no restart and under
    /// [`Workloads::address_turn`], as [`Workloads::answer_by_hosts`] does on its own network. A
    /// name it no longer answers by stays until the container is replaced, as there.
    async fn answer_by_app_names(
        &self,
        c: &Container,
        p: &ProcessSpec,
    ) -> Result<Option<ever_one_node_proto::runtime::Rejoined>, ApplyError> {
        let Some(app) = p.app_network() else {
            return Ok(None);
        };
        if p.app_aliases.is_empty()
            || c.state != "running"
            || app == p.home_network()
            || !c.networks.contains(&app)
        {
            return Ok(None);
        }
        let on = self.engine.inspect(&c.id, &app).await?.aliases;
        if p.app_aliases.iter().all(|a| on.contains(a)) {
            return Ok(None);
        }
        let turn = self.address_turn().await;
        let moved = self
            .engine
            .rejoin(&c.id, &app, &aliases_on(p, &app))
            .await?;
        drop(turn);
        if let Some(address) = &moved {
            tracing::warn!(
                container = %c.name,
                network = %app,
                address = %address,
                "workloads: a replica rejoined its app's network at another address"
            );
        }
        Ok(Some(ever_one_node_proto::runtime::Rejoined {
            container: c.name.clone(),
            network: app,
            new_address: moved,
        }))
    }

    /// Removes the networks `plan` names, each only once nothing is on it (spec 089 / H68 decision
    /// 12: an app's own network while a container of the app's needs, or a one-off run, is still
    /// on it).
    async fn remove_networks(&self, plan: &NodePlan) -> Result<(), ApplyError> {
        let on: BTreeSet<String> = self
            .engine
            .containers()
            .await?
            .into_iter()
            .flat_map(|c| c.networks)
            .collect();
        for n in self.engine.networks().await?.iter().filter(|n| {
            managed(&n.labels) && plan.networks_remove.contains(&n.name) && !on.contains(&n.name)
        }) {
            self.engine.remove_network(&n.id).await?;
        }
        Ok(())
    }

    /// Whether a scoped apply may remove network `name`: only one its own processes used.
    fn network_of_scope(&self, name: &str, scope: Option<&[String]>, kept: &Kept) -> bool {
        let _ = self;
        kept.desired
            .iter()
            .any(|p| in_scope(scope, p) && joined(p).any(|n| n == name))
    }

    /// Makes the engine hold `desired`.
    ///
    /// # Errors
    /// [`ApplyError::Stale`] for an older generation (nothing changes);
    /// [`ApplyError::OutOfScope`] for a process outside the state's scope;
    /// [`ApplyError::Names`] when two processes would take one name; the engine's.
    pub async fn apply(&self, desired: &NodeState) -> Result<NodePlan, ApplyError> {
        let scope = desired.scope.as_deref();
        if let Some(p) = desired.processes.iter().find(|p| !in_scope(scope, p)) {
            return Err(ApplyError::OutOfScope(p.key()));
        }
        for job in &desired.jobs {
            if !scope.is_none_or(|keys| keys.contains(&job.scope())) {
                return Err(ApplyError::OutOfScope(job.key()));
            }
            if let Some(why) = job_problem(job, &desired.processes) {
                return Err(ApplyError::Job(why));
            }
        }
        let mut kept = self.kept.lock().await;
        let floor = kept.floor(scope);
        if desired.generation < floor {
            return Err(ApplyError::Stale {
                got: desired.generation,
                last: floor,
            });
        }
        if let Some(why) = name_taken(desired, &kept.desired) {
            return Err(ApplyError::Names(why));
        }
        let mut plan = self.plan_from(desired, &kept).await?;
        self.create_networks(desired, &plan).await?;
        self.create_volumes(desired).await?;
        self.create_containers(desired, &plan).await?;
        plan.rejoined = self.answer_by_hosts(desired, &plan).await?;
        // Then what no longer belongs: managed containers of the scope only.
        let containers = self.engine.containers().await?;
        for c in containers.iter().filter(|c| {
            managed(&c.labels) && covers(scope, &c.labels) && plan.remove.contains(&c.name)
        }) {
            if c.state == "running" || c.state == "restarting" {
                let grace = desired
                    .processes
                    .iter()
                    .chain(kept.desired.iter())
                    .find(|p| self.of_process(c, p))
                    .and_then(|p| p.stop_grace_s)
                    .unwrap_or(30);
                self.engine.stop(&c.id, grace).await?;
            }
            remove(self.engine.as_ref(), c).await?;
        }
        Self::record_rollouts(&mut kept, desired, &plan, &containers, |c, p| {
            self.of_process(c, p)
        });
        let renamed = self.join_app_networks(desired).await?;
        plan.rejoined.extend(renamed);
        self.remove_networks(&plan).await?;
        kept.images.extend(
            desired
                .processes
                .iter()
                .map(|p| p.image.clone())
                .chain(desired.keep_images.iter().cloned()),
        );
        match scope {
            None => {
                kept.generation = desired.generation;
                kept.scopes.clear();
                kept.desired.clone_from(&desired.processes);
                kept.keep.clear();
                kept.keep.insert(String::new(), desired.keep_images.clone());
                kept.volumes.clear();
                kept.volumes.insert(String::new(), desired.volumes.clone());
                kept.inline_volumes.clear();
                kept.inline_volumes
                    .insert(String::new(), desired.inline_volumes.clone());
                kept.jobs.clone_from(&desired.jobs);
            }
            Some(keys) => {
                for key in keys {
                    kept.volumes.insert(key.clone(), desired.volumes.clone());
                    kept.inline_volumes
                        .insert(key.clone(), desired.inline_volumes.clone());
                    kept.scopes.insert(key.clone(), desired.generation);
                    if desired.processes.is_empty() {
                        kept.keep.remove(key);
                    } else {
                        kept.keep.insert(key.clone(), desired.keep_images.clone());
                    }
                }
                kept.desired.retain(|p| !in_scope(scope, p));
                kept.desired.extend(desired.processes.iter().cloned());
                kept.jobs.retain(|j| !keys.contains(&j.scope()));
                kept.jobs.extend(desired.jobs.iter().cloned());
            }
        }
        kept.hold_suspensions();
        self.keep(&kept);
        Ok(plan)
    }

    /// Takes which jobs of a scope are suspended (spec 040 / H19 decision 24): `false`, and
    /// nothing changes, when an apply of the scope newer than it holds the set already.
    pub async fn suspend(&self, ask: &JobsSuspend) -> bool {
        let mut kept = self.kept.lock().await;
        if ask.as_of < kept.floor(Some(std::slice::from_ref(&ask.scope))) {
            return false;
        }
        kept.suspensions.insert(
            ask.scope.clone(),
            Suspension {
                as_of: ask.as_of,
                jobs: ask.suspended.iter().cloned().collect(),
            },
        );
        kept.hold_suspensions();
        self.keep(&kept);
        true
    }

    /// Starts (or forgets) each process's rollout record: a process with replicas of another
    /// definition still serving is being rolled.
    fn record_rollouts(
        kept: &mut Kept,
        desired: &NodeState,
        plan: &NodePlan,
        containers: &[Container],
        of_process: impl Fn(&Container, &ProcessSpec) -> bool,
    ) {
        let scope = desired.scope.as_deref();
        // A process with replicas of another definition still serving is being rolled.
        let now_ms = now_ms();
        for p in &desired.processes {
            let key = rollout_key(p);
            let template = p.template.clone().unwrap_or_default();
            let rolling = plan.keep.iter().any(|name| {
                containers
                    .iter()
                    .any(|c| &c.name == name && of_process(c, p) && !p.is_current(c))
            });
            let same = kept
                .rollouts
                .get(&key)
                .is_some_and(|r| r.template == template && r.state == RolloutStatus::PROGRESSING);
            if rolling && !same {
                kept.rollouts.insert(
                    key,
                    RolloutStatus {
                        key: p.key(),
                        template,
                        state: RolloutStatus::PROGRESSING.into(),
                        reason: None,
                        cause: None,
                        started_ms: now_ms,
                    },
                );
            } else if !rolling
                && kept
                    .rollouts
                    .get(&key)
                    .is_some_and(|r| r.template != template)
            {
                kept.rollouts.remove(&key);
            }
        }
        // The records of processes no longer applied go: those a whole-node apply leaves out, and
        // those of its scope a scoped apply leaves out.
        kept.rollouts.retain(|k, _| {
            desired.processes.iter().any(|p| rollout_key(p) == *k)
                || scope.is_some_and(|keys| !keys.iter().any(|s| k.starts_with(&format!("{s}/"))))
        });
    }

    async fn create_networks(
        &self,
        desired: &NodeState,
        plan: &NodePlan,
    ) -> Result<(), ApplyError> {
        for name in &plan.networks_create {
            let mut labels = desired
                .networks
                .iter()
                .find(|n| &n.name == name)
                .map(|n| n.labels.clone())
                .or_else(|| {
                    desired
                        .processes
                        .iter()
                        .find(|p| joined(p).any(|n| &n == name))
                        .map(|p| {
                            let mut labels: BTreeMap<String, String> = [
                                (LABEL_WORKSPACE, p.workspace.clone()),
                                (LABEL_PROJECT, p.project.clone()),
                                (LABEL_ENVIRONMENT, p.environment.clone()),
                            ]
                            .into_iter()
                            .map(|(k, v)| (k.to_owned(), v))
                            .collect();
                            // An app's own network (spec 089 / H68 decision 12) says so.
                            if p.app_network().as_ref() == Some(name) {
                                labels.insert(LABEL_APP_NETWORK.to_owned(), name.clone());
                            }
                            labels
                        })
                })
                .unwrap_or_default();
            labels.insert(MANAGED.to_owned(), "true".to_owned());
            self.engine.create_network(name, &labels, false).await?;
        }
        Ok(())
    }

    /// Creates the state's volumes the engine does not hold yet (spec 034 / H13), after checking
    /// that every volume a process mounts is one of them: an engine creates a volume a container
    /// names on its own, and it would not be One's. Volumes are never removed here (decision 9).
    async fn create_volumes(&self, desired: &NodeState) -> Result<(), ApplyError> {
        for p in &desired.processes {
            if let Some(m) = p.volumes.iter().find(|m| {
                m.host_path.is_none() && !desired.volumes.iter().any(|v| v.name == m.name)
            }) {
                return Err(ApplyError::Volume(format!(
                    "`{}` mounts `{}`, which the state does not hold",
                    p.process, m.name
                )));
            }
            // A bind volume's host path, checked here too so a refusal comes before anything
            // is made.
            for m in p.volumes.iter().filter(|m| m.host_path.is_some()) {
                crate::bind::source(self.engine.as_ref(), &self.host, m)
                    .await
                    .map_err(|why| ApplyError::Volume(format!("`{}`: {why}", p.process)))?;
            }
        }
        for volume in &desired.volumes {
            crate::volumes::ensure(self.engine.as_ref(), self.images.as_deref(), volume)
                .await
                .map_err(|(_, why)| ApplyError::Volume(why))?;
        }
        Ok(())
    }

    /// Refuses `process` when it mounts an `image` volume this agent has not opened: the engine
    /// would bind the empty mount point, and the replica would write to the host's disk outside
    /// the volume (spec 034 / H13).
    async fn image_volumes_open(&self, process: &ProcessSpec) -> Result<(), ApplyError> {
        let named: Vec<&str> = process
            .volumes
            .iter()
            .filter(|v| v.host_path.is_none())
            .map(|v| v.name.as_str())
            .collect();
        if named.is_empty() {
            return Ok(());
        }
        let volumes = self.engine.volumes().await?;
        for v in volumes
            .iter()
            .filter(|v| named.contains(&v.name.as_str()) && crate::volumes::image::is_image(v))
        {
            if !self.images.as_ref().is_some_and(|i| i.is_open(&v.name)) {
                return Err(ApplyError::Volume(format!(
                    "`{}`: the volume `{}` is not open on this server (its image is not mounted), \
                     so nothing starts on it",
                    process.process, v.name
                )));
            }
        }
        Ok(())
    }

    /// The device throttles of `process`'s volumes with IO limits (spec 034 / H13 decision
    /// 11): each an `image` volume this agent opened, throttled on its loop device. A volume with
    /// limits that is not one is refused, rather than run unthrottled.
    fn throttles(
        &self,
        process: &ProcessSpec,
    ) -> Result<Vec<crate::engine::DeviceThrottle>, ApplyError> {
        const MB: u64 = 1_000_000;
        process
            .volumes
            .iter()
            .filter_map(|v| v.io.map(|io| (v, io)))
            .map(|(v, io)| {
                let device = self
                    .images
                    .as_ref()
                    .and_then(|i| i.device(&v.name))
                    .ok_or_else(|| {
                        ApplyError::Volume(format!(
                            "`{}`: the volume `{}` has IO limits, which only an open `image` \
                             volume can take",
                            process.process, v.name
                        ))
                    })?;
                Ok(crate::engine::DeviceThrottle {
                    device,
                    read_bps: io.read_mbps.map(|m| u64::from(m) * MB),
                    write_bps: io.write_mbps.map(|m| u64::from(m) * MB),
                    read_iops: io.read_iops.map(u64::from),
                    write_iops: io.write_iops.map(u64::from),
                })
            })
            .collect()
    }

    async fn create_containers(
        &self,
        desired: &NodeState,
        plan: &NodePlan,
    ) -> Result<(), ApplyError> {
        for process in &desired.processes {
            for replica in 0..process.replicas {
                let name = process.container_name(replica);
                if !plan.create.contains(&name) {
                    continue;
                }
                self.pull(process).await?;
                let mut labels = process.labels(replica, desired.generation);
                if process.user.is_none() {
                    let user = self.engine.image_user(&process.image).await?;
                    if user.is_none_or(|u| {
                        u.is_empty()
                            || u == "0"
                            || u == "root"
                            || u.starts_with("0:")
                            || u.starts_with("root:")
                    }) {
                        labels.insert(LABEL_ROOT.to_owned(), "true".to_owned());
                    }
                }
                self.image_volumes_open(process).await?;
                let throttles = self.throttles(process)?;
                // Secrets and files just in time: values in memory, files on a tmpfs.
                let (env, mut mounts) = self.secrets_for(process, &name).await?;
                // The node's volumes by name, and bind volumes by their resolved host path
                // (spec 034 / H13).
                for v in &process.volumes {
                    let source = if v.host_path.is_some() {
                        crate::bind::source(self.engine.as_ref(), &self.host, v)
                            .await
                            .map_err(|why| {
                                ApplyError::Volume(format!("`{}`: {why}", process.process))
                            })?
                    } else {
                        v.name.clone()
                    };
                    mounts.push(crate::engine::Mount {
                        source,
                        target: v.path.clone(),
                        read_only: v.read_only,
                    });
                }
                if process
                    .runtime
                    .as_ref()
                    .is_some_and(|r| !r.scratch.is_empty())
                {
                    labels.insert(LABEL_SCRATCH.to_owned(), "true".to_owned());
                }
                let spec = ContainerSpec {
                    name,
                    image: process.image.clone(),
                    entrypoint: process.command.clone(),
                    args: process.args.clone(),
                    env,
                    labels,
                    network: process.home_network().to_owned(),
                    alias: process.process.clone(),
                    extra_networks: joins(process, None),
                    aliases: process.aliases.clone(),
                    user: process.user.clone(),
                    limits: process.limits,
                    restart: process.restart,
                    runtime: process.runtime.clone().unwrap_or_default(),
                    throttles,
                    mounts,
                };
                // A container starts with no health of its own: a replica of the same name
                // drained and removed before it (a fast rollback) must not hand over its
                // `draining` or its `ready`.
                self.health
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&spec.name);
                let id = self.engine.create(&spec).await?;
                self.engine.start(&id).await?;
            }
        }
        Ok(())
    }

    /// The engine the workloads run on (runs, spec 040, start their containers on it too).
    pub(crate) fn engine(&self) -> Arc<dyn Engine> {
        self.engine.clone()
    }

    /// The turn to take an address on a One network outside an apply (a run's container): no
    /// replica is off its network meanwhile ([`Workloads::answer_by_hosts`]).
    pub(crate) async fn address_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.addresses.lock().await
    }

    /// Makes each running replica the plan keeps answer by its process's more names
    /// ([`ProcessSpec::aliases`]) where it does not yet (spec 026 / H05 decision 5: one created
    /// before them): it leaves its network and joins it again by them, at its address, with no
    /// restart and under [`Workloads::address_turn`]. A replica of an older definition, still
    /// serving, is left as it is: it goes with the rollout.
    async fn answer_by_hosts(
        &self,
        desired: &NodeState,
        plan: &NodePlan,
    ) -> Result<Vec<ever_one_node_proto::runtime::Rejoined>, ApplyError> {
        let mut out = Vec::new();
        let named: Vec<&ProcessSpec> = desired
            .processes
            .iter()
            .filter(|p| {
                !p.aliases.is_empty()
                    && p.network != crate::engine::HOST_NETWORK
                    && p.network != crate::engine::NO_NETWORK
            })
            .collect();
        if named.is_empty() {
            return Ok(out);
        }
        let all = self.engine.containers().await?;
        for p in named {
            for c in all.iter().filter(|c| {
                plan.keep.contains(&c.name)
                    && c.state == "running"
                    && self.of_process(c, p)
                    && p.is_current(c)
            }) {
                let on = self.engine.inspect(&c.id, p.home_network()).await?.aliases;
                if p.aliases.iter().all(|a| on.contains(a)) {
                    continue;
                }
                let joined_as: Vec<String> = std::iter::once(p.process.clone())
                    .chain(p.aliases.iter().cloned())
                    .collect();
                let turn = self.address_turn().await;
                let moved = self
                    .engine
                    .rejoin(&c.id, p.home_network(), &joined_as)
                    .await?;
                drop(turn);
                if let Some(address) = &moved {
                    tracing::warn!(
                        container = %c.name,
                        network = %p.home_network(),
                        address = %address,
                        "workloads: a replica rejoined its network at another address"
                    );
                }
                out.push(ever_one_node_proto::runtime::Rejoined {
                    container: c.name.clone(),
                    network: p.home_network().to_owned(),
                    new_address: moved,
                });
            }
        }
        Ok(out)
    }

    /// Where a run inside a replica goes (spec 040 decision 16): a ready replica of its template
    /// process (the current definition's first, by name), as `(id, name)`, and the run's own
    /// variables, plain values over the replica's. Refused when the process does not run here, or
    /// no replica of it is ready.
    pub(crate) async fn exec_target(
        &self,
        start: &ever_one_node_proto::run::RunStart,
    ) -> Result<(String, String, BTreeMap<String, String>), String> {
        use ever_one_node_proto::run::RunTemplate;
        let RunTemplate::Process(process) = &start.template else {
            return Err("a run inside a replica names its process".into());
        };
        let p = self
            .kept
            .lock()
            .await
            .desired
            .iter()
            .find(|p| {
                p.workspace == start.workspace
                    && p.resource == start.resource
                    && &p.process == process
            })
            .cloned()
            .ok_or_else(|| {
                format!(
                    "process `{process}` of `{}` does not run on this node",
                    start.resource
                )
            })?;
        let containers = self.engine.containers().await.map_err(|e| e.to_string())?;
        let mut ready: Vec<&Container> = containers
            .iter()
            .filter(|c| self.of_process(c, &p) && self.is_ready_now(c, &p))
            .collect();
        ready.sort_by_key(|c| (!p.is_current(c), c.name.clone()));
        let replica = ready
            .first()
            .ok_or_else(|| format!("no replica of `{process}` is ready"))?;
        let mut env = BTreeMap::new();
        for e in &start.env {
            let Some(value) = &e.value else {
                return Err(format!(
                    "`{}`: a run inside a replica takes plain values (the replica has its secrets)",
                    e.name
                ));
            };
            env.insert(e.name.clone(), value.clone());
        }
        Ok((replica.id.clone(), replica.name.clone(), env))
    }

    /// A run's container (spec 040 decision 18): from a process the node runs for the run's
    /// resource (its image, variables, secrets, files, volumes, network, user, limits and runtime
    /// options, as the last apply gave them) or from an image on the environment's network; with
    /// the run's command, its variables over the template's, no ports, no checks, never
    /// restarted. Secret values are fetched just in time and held in memory, as a process's.
    pub(crate) async fn run_spec(
        &self,
        start: &ever_one_node_proto::run::RunStart,
        name: &str,
        labels: BTreeMap<String, String>,
    ) -> Result<ContainerSpec, String> {
        use ever_one_node_proto::run::RunTemplate;
        let template = match &start.template {
            RunTemplate::Process(process) => {
                let found = self
                    .kept
                    .lock()
                    .await
                    .desired
                    .iter()
                    .find(|p| {
                        p.workspace == start.workspace
                            && p.resource == start.resource
                            && &p.process == process
                    })
                    .cloned();
                Some(found.ok_or_else(|| {
                    format!(
                        "process `{process}` of `{}` does not run on this node",
                        start.resource
                    )
                })?)
            }
            RunTemplate::Image(_) => None,
            // A host task is the runs' own (spec 040 decision 27): never a container of One's.
            RunTemplate::Host(_) => {
                return Err("a host task runs on the server itself, from no template".into());
            }
        };
        let mut spec = if let Some(p) = &template {
            self.run_from_process(p, start, name).await?
        } else {
            run_from_image(start, name)?
        };
        // The image is pulled when the node does not hold it, with a credential One mints for
        // the pull when it is in one of the workspace's registries (decision 19).
        self.pull_image(&start.workspace, &start.resource, &spec.image)
            .await
            .map_err(|e| e.to_string())?;
        for e in &start.env {
            let value = match (&e.value, &e.value_from, &template) {
                (Some(value), _, _) => value.clone(),
                (None, Some(reference), Some(p)) => self
                    .secret(p, SecretKind::Env, reference)
                    .await
                    .map_err(|e| e.to_string())?,
                (None, Some(_), None) => {
                    return Err(format!(
                        "`{}`: a secret reaches a run through its process's template",
                        e.name
                    ));
                }
                (None, None, _) => String::new(),
            };
            spec.env.insert(e.name.clone(), value);
        }
        spec.entrypoint.clone_from(&start.command);
        spec.labels = labels;
        if start.no_network {
            crate::engine::NO_NETWORK.clone_into(&mut spec.network);
            spec.extra_networks.clear();
        }
        if start.cpu_millis > 0 {
            spec.limits.cpu_millis = start.cpu_millis;
        }
        if start.memory_mib > 0 {
            spec.limits.memory_mib = start.memory_mib;
        }
        Ok(spec)
    }

    /// A run's container from the process `p` the node runs: its image, variables (secrets just
    /// in time), files, volumes (all, or none when the run says `volumes: []`), network, user,
    /// limits and runtime options.
    async fn run_from_process(
        &self,
        p: &ProcessSpec,
        start: &ever_one_node_proto::run::RunStart,
        name: &str,
    ) -> Result<ContainerSpec, String> {
        self.image_volumes_open(p)
            .await
            .map_err(|e| e.to_string())?;
        let throttles = self.throttles(p).map_err(|e| e.to_string())?;
        let (env, mut mounts) = self.secrets_for(p, name).await.map_err(|e| e.to_string())?;
        if start.volumes.as_ref().is_none_or(|v| !v.is_empty()) {
            for v in &p.volumes {
                let source = if v.host_path.is_some() {
                    crate::bind::source(self.engine.as_ref(), &self.host, v).await?
                } else {
                    v.name.clone()
                };
                mounts.push(crate::engine::Mount {
                    source,
                    target: v.path.clone(),
                    read_only: v.read_only,
                });
            }
        }
        Ok(ContainerSpec {
            name: name.to_owned(),
            image: p.image.clone(),
            entrypoint: Vec::new(),
            args: Vec::new(),
            env,
            labels: BTreeMap::new(),
            network: p.home_network().to_owned(),
            alias: name.to_owned(),
            extra_networks: joins(p, Some(name)),
            aliases: Vec::new(),
            user: p.user.clone(),
            limits: p.limits,
            restart: Restart::Never,
            runtime: p.runtime.clone().unwrap_or_default(),
            throttles,
            mounts,
        })
    }

    /// `p`'s environment with its secret variables, and its files written under `files_dir` (one
    /// directory per container) and mounted read-only (spec 025 decision 12). A secret value is
    /// asked of One the first time and held in memory; nothing secret is written outside a tmpfs.
    async fn secrets_for(
        &self,
        p: &ProcessSpec,
        container: &str,
    ) -> Result<(BTreeMap<String, String>, Vec<crate::engine::Mount>), ApplyError> {
        let mut env = p.env.clone();
        for s in &p.secret_env {
            let value = self.secret(p, SecretKind::Env, &s.value_from).await?;
            env.insert(s.name.clone(), value);
        }
        let mut mounts = Vec::new();
        if p.files.is_empty() {
            return Ok((env, mounts));
        }
        let table = match &self.mounts {
            Some(table) => table.clone(),
            None => std::fs::read_to_string("/proc/mounts").unwrap_or_default(),
        };
        let dir = self.files_dir.join(container);
        let _ = std::fs::remove_dir_all(&dir);
        for (i, f) in p.files.iter().enumerate() {
            let content = match (&f.content, &f.secret) {
                (Some(content), _) => content.clone(),
                (None, Some(reference)) => self.secret(p, SecretKind::File, reference).await?,
                // A certificate's part, before the process starts.
                (None, None) => match &f.certificate {
                    Some(c) => self.certificate(p, c).await?,
                    None => String::new(),
                },
            };
            let path = crate::desired::write_secret_file(
                &dir,
                &table,
                &format!("file-{i}"),
                content.as_bytes(),
            )
            .map_err(|e| ApplyError::Secret(format!("`{}`: `{}`: {e}", p.process, f.path)))?;
            own(&path, f)
                .map_err(|e| ApplyError::Secret(format!("`{}`: `{}`: {e}", p.process, f.path)))?;
            mounts.push(crate::engine::Mount {
                source: path.to_string_lossy().into_owned(),
                target: f.path.clone(),
                read_only: true,
            });
        }
        Ok((env, mounts))
    }

    /// The part of the certificate `c` names for a file of `p`, from memory (the latest an edge
    /// state delivered) or asked of One (`certificate.value`, spec H06 decision 10c): a process
    /// never starts on an empty certificate file. One refusing (`no-certificate` when it holds
    /// none) starts nothing.
    async fn certificate(
        &self,
        p: &ProcessSpec,
        c: &FileCertificate,
    ) -> Result<String, ApplyError> {
        let held = self
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&c.host)
            .cloned();
        let (chain, key) = if let Some(pair) = held {
            pair
        } else {
            let asker = self
                .asker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .ok_or_else(|| {
                    ApplyError::Secret(format!(
                        "`{}`: no-certificate: {}: the certificate is fetched from One, which \
                         is not linked",
                        p.process, c.host
                    ))
                })?;
            let ask = CertificateAsk {
                workspace: p.workspace.clone(),
                resource: p.resource.clone(),
                process: p.process.clone(),
                host: c.host.clone(),
            };
            let answer = asker
                .ask(
                    CERTIFICATE_VALUE,
                    serde_json::to_value(&ask).unwrap_or_default(),
                )
                .await
                .map_err(|e| ApplyError::Secret(format!("`{}`: {e}", p.process)))?;
            let CertificateAnswer { chain_pem, key_pem } =
                serde_json::from_value(answer).map_err(|_| {
                    ApplyError::Secret(format!(
                        "`{}`: One's answer for the certificate of {} does not read",
                        p.process, c.host
                    ))
                })?;
            self.delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(c.host.clone(), (chain_pem.clone(), key_pem.clone()));
            (chain_pem, key_pem)
        };
        Ok(if c.key { key } else { chain })
    }

    /// The value of `reference` for `p`, from memory or asked of One (`secret.value`).
    async fn secret(
        &self,
        p: &ProcessSpec,
        kind: SecretKind,
        reference: &SecretOnNode,
    ) -> Result<String, ApplyError> {
        let key = (
            p.resource.clone(),
            p.process.clone(),
            kind,
            reference.release.clone(),
            reference.secret.clone(),
        );
        if let Some(value) = self
            .secret_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
        {
            return Ok(value.clone());
        }
        let asker = self
            .asker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                ApplyError::Secret(format!(
                    "`{}`: the secret `{}` is fetched from One, which is not linked",
                    p.process, reference.secret
                ))
            })?;
        let ask = SecretAsk {
            workspace: p.workspace.clone(),
            resource: p.resource.clone(),
            process: p.process.clone(),
            secret: reference.clone(),
            kind,
        };
        let answer = asker
            .ask(SECRET_VALUE, serde_json::to_value(&ask).unwrap_or_default())
            .await
            .map_err(|e| {
                ApplyError::Secret(format!(
                    "`{}`: the secret `{}` was not fetched: {e}",
                    p.process, reference.secret
                ))
            })?;
        let SecretAnswer { value } = serde_json::from_value(answer).map_err(|_| {
            ApplyError::Secret(format!(
                "`{}`: One's answer for the secret `{}` is not a value",
                p.process, reference.secret
            ))
        })?;
        self.secret_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, value.clone());
        Ok(value)
    }

    /// Forgets the secret values no process last applied names, and removes the files of the
    /// containers that are gone.
    fn forget(&self, desired: &[ProcessSpec], live: &BTreeSet<String>) {
        let named: BTreeSet<(String, String, String)> = desired
            .iter()
            .flat_map(|p| {
                p.secret_env
                    .iter()
                    .map(|s| &s.value_from)
                    .chain(p.files.iter().filter_map(|f| f.secret.as_ref()))
                    .map(|r| (p.resource.clone(), p.process.clone(), r.release.clone()))
            })
            .collect();
        self.secret_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(resource, process, _, release, _), _| {
                named.contains(&(resource.clone(), process.clone(), release.clone()))
            });
        if let Ok(entries) = std::fs::read_dir(&self.files_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !live.contains(&name) {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    }

    fn keep(&self, kept: &Kept) {
        let written = serde_json::to_value(kept)
            .map_err(|e| e.to_string())
            .and_then(|v| self.store.save(&v).map_err(|e| e.to_string()));
        if let Err(e) = written {
            tracing::error!(error = %e, "workloads: what was applied could not be kept");
        }
    }

    /// Holds the processes last applied on the engine while nobody asks (H04 decision 12): a
    /// missing container is created again, a stopped one whose restart policy wants it running is
    /// started, and a managed one that was not asked for is removed. What it corrected is kept as
    /// drift, which `observe` answers. Nothing happens before the first apply, so a node whose
    /// record was lost never removes what runs.
    ///
    /// # Errors
    /// The engine's; what was corrected before stays corrected.
    pub async fn reconcile(&self) -> Result<Vec<Drift>, ApplyError> {
        let mut kept = self.kept.lock().await;
        let generation = kept.floor(None);
        if generation == 0 {
            return Ok(Vec::new());
        }
        let state = NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: Vec::new(),
            processes: kept.desired.clone(),
            keep_images: Vec::new(),
            scope: None,
        };
        let plan = self.plan_from(&state, &kept).await?;
        let at_ms = now_ms();
        let scope_of = |name: &str| {
            state
                .processes
                .iter()
                .find(|p| (0..p.replicas).any(|r| p.container_name(r) == name))
                .map(ProcessSpec::scope)
                .unwrap_or_default()
        };
        let drift = |action: &str, container: &str, scope: String| Drift {
            at_ms,
            action: action.to_owned(),
            container: container.to_owned(),
            scope,
        };
        let mut found = Vec::new();
        self.create_networks(&state, &plan).await?;
        self.create_containers(&state, &plan).await?;
        for name in &plan.create {
            found.push(drift("recreated", name, scope_of(name)));
        }
        for c in self.engine.containers().await? {
            if !managed(&c.labels) {
                continue;
            }
            if plan.remove.contains(&c.name) {
                if c.state == "running" || c.state == "restarting" {
                    self.engine.stop(&c.id, 30).await?;
                }
                remove(self.engine.as_ref(), &c).await?;
                let scope = scope_key(
                    c.labels.get(LABEL_ENVIRONMENT).map_or("", String::as_str),
                    c.labels.get(LABEL_RESOURCE).map_or("", String::as_str),
                );
                found.push(drift("removed", &c.name, scope));
            } else if plan.keep.contains(&c.name) && wants_running(&state, &c) {
                self.engine.start(&c.id).await?;
                found.push(drift("restarted", &c.name, scope_of(&c.name)));
            }
        }
        self.remove_networks(&plan).await?;
        let live: BTreeSet<String> = self
            .engine
            .containers()
            .await?
            .into_iter()
            .filter(|c| managed(&c.labels))
            .map(|c| c.name)
            .collect();
        self.forget(&kept.desired, &live);
        if !found.is_empty() {
            kept.drift.extend(found.iter().cloned());
            let excess = kept.drift.len().saturating_sub(DRIFT_KEPT);
            kept.drift.drain(..excess);
            self.keep(&kept);
        }
        Ok(found)
    }

    /// The scheduled jobs the node's applied states hold, every scope (spec 040 / H19).
    pub async fn jobs(&self) -> Vec<JobSpec> {
        self.kept.lock().await.jobs.clone()
    }

    /// The managed containers and the processes last applied, of `scope` (or the whole node),
    /// and the last generation applied.
    ///
    /// # Errors
    /// The engine's.
    pub async fn observe(&self, scope: Option<&[String]>) -> Result<NodeObserved, EngineError> {
        let containers = self.engine.containers().await?;
        let kept = self.kept.lock().await;
        let specs = by_container(&kept.desired);
        let mut seen = Vec::new();
        for c in containers
            .iter()
            .filter(|c| managed(&c.labels) && covers(scope, &c.labels))
        {
            let spec = specs.get(c.name.as_str()).copied();
            let network = spec.map_or("", ProcessSpec::home_network);
            let inspected = self
                .engine
                .inspect(&c.id, network)
                .await
                .unwrap_or_default();
            let health = self.health_of(&c.name);
            let mut one = observed(c);
            one.ready = spec
                .and_then(|s| s.readiness.as_ref())
                .map(|_| c.state == "running" && health.ready);
            one.restarts = inspected.restarts + health.restarts;
            one.oom_killed = inspected.oom_killed;
            one.draining = health.draining;
            one.aliases = inspected.aliases;
            seen.push(one);
        }
        let held: BTreeSet<String> = self
            .engine
            .volumes()
            .await?
            .into_iter()
            .map(|v| v.name)
            .collect();
        let volumes = kept
            .volumes
            .iter()
            .filter(|(key, _)| key.is_empty() || scope.is_none_or(|keys| keys.contains(*key)))
            .flat_map(|(_, vs)| vs.iter())
            .filter(|v| held.contains(&v.name))
            .cloned()
            .collect();
        let inline_volumes = kept
            .inline_volumes
            .iter()
            .filter(|(key, _)| key.is_empty() || scope.is_none_or(|keys| keys.contains(*key)))
            .flat_map(|(_, vs)| vs.iter().cloned())
            .collect();
        Ok(NodeObserved {
            generation: kept.floor(None),
            containers: seen,
            volumes,
            inline_volumes,
            desired: kept
                .desired
                .iter()
                .filter(|p| in_scope(scope, p))
                .cloned()
                .collect(),
            drift: kept
                .drift
                .iter()
                .filter(|d| scope.is_none_or(|keys| keys.contains(&d.scope)))
                .cloned()
                .collect(),
            rollouts: kept
                .rollouts
                .iter()
                .filter(|(k, _)| {
                    scope.is_none_or(|keys| keys.iter().any(|s| k.starts_with(&format!("{s}/"))))
                })
                .map(|(_, r)| r.clone())
                .collect(),
        })
    }
}

impl ProcessSpecExt for ProcessSpec {
    fn is_current(&self, c: &Container) -> bool {
        match &self.template {
            Some(t) => c.labels.get(LABEL_TEMPLATE) == Some(t),
            // Without a template hash the release names the definition (and the replicas).
            None => c.name.ends_with(&format!("-{}", self.definition())),
        }
    }
}

/// A process's replicas as the controller sees them.
trait ProcessSpecExt {
    /// Whether `c` is of this definition.
    fn is_current(&self, c: &Container) -> bool;
}

impl Workloads {
    /// Whether `c` is a replica of `p` (any definition).
    fn of_process(&self, c: &Container, p: &ProcessSpec) -> bool {
        let _ = self;
        managed(&c.labels)
            && c.labels.get(LABEL_ENVIRONMENT) == Some(&p.environment)
            && c.labels.get(LABEL_RESOURCE) == Some(&p.resource)
            && c.labels.get(LABEL_PROCESS) == Some(&p.process)
    }

    /// Whether every process `p` depends on is up (decision 17): one of its current replicas runs
    /// (`started`) or is ready (`healthy`). A dependency that is not among `processes` does not
    /// hold `p` back (the workload's own check refuses it before).
    fn deps_ready(
        &self,
        p: &ProcessSpec,
        processes: &[ProcessSpec],
        containers: &[Container],
    ) -> bool {
        p.depends_on.iter().all(|dep| {
            let Some(q) = processes
                .iter()
                .find(|q| q.process == dep.process && q.scope() == p.scope())
            else {
                return true;
            };
            containers
                .iter()
                .filter(|c| self.of_process(c, q) && q.is_current(c))
                .any(|c| {
                    if dep.healthy {
                        self.is_ready_now(c, q)
                    } else {
                        c.state == "running"
                    }
                })
        })
    }

    /// Starts the replicas of processes that waited for their dependencies, now up (decision
    /// 17); one being rolled out is the rollout's.
    async fn start_waiting(
        &self,
        processes: &[ProcessSpec],
        containers: &[Container],
        kept: &Kept,
        generation: u64,
    ) -> Result<(), ApplyError> {
        for p in processes.iter().filter(|p| !p.depends_on.is_empty()) {
            let rolling = kept
                .rollouts
                .get(&rollout_key(p))
                .is_some_and(|r| r.state == RolloutStatus::PROGRESSING);
            if rolling || !self.deps_ready(p, processes, containers) {
                continue;
            }
            for replica in 0..p.replicas {
                if !containers
                    .iter()
                    .any(|c| c.name == p.container_name(replica))
                {
                    self.start_replica(p, replica, generation).await?;
                }
            }
        }
        Ok(())
    }

    /// Whether `c` serves now: running, not draining, and ready when its process has a
    /// readiness probe. An earlier definition's replica is judged by its own probe results.
    fn is_ready_now(&self, c: &Container, p: &ProcessSpec) -> bool {
        if c.state != "running" {
            return false;
        }
        let health = self.health_of(&c.name);
        !health.draining && (p.readiness.is_none() || health.ready)
    }

    /// Carries the rollouts on (decisions 13-16), once per supervisor tick: an old replica is
    /// drained and stopped for each new one ready (for `min_ready_s`) beyond what may be
    /// unavailable, new replicas start as room allows, a rollout past its timeout is abandoned
    /// (its new replicas go, the old ones keep serving) and one with every replica new and ready
    /// is done.
    ///
    /// # Errors
    /// The engine's.
    pub async fn advance(&self, now_ms: u64) -> Result<(), ApplyError> {
        let mut kept = self.kept.lock().await;
        let containers = self.engine.containers().await?;
        let processes = kept.desired.clone();
        let generation = kept.floor(None);
        for p in &processes {
            let key = rollout_key(p);
            let Some(record) = kept.rollouts.get(&key).cloned() else {
                continue;
            };
            if record.state != RolloutStatus::PROGRESSING {
                continue;
            }
            let policy = p.rollout.unwrap_or_default();
            let mine: Vec<&Container> = containers
                .iter()
                .filter(|c| self.of_process(c, p))
                .collect();
            let (new, old): (Vec<&Container>, Vec<&Container>) =
                mine.into_iter().partition(|c| p.is_current(c));
            let min_ready_ms = u64::from(policy.min_ready_s) * 1000;
            let new_ready = new
                .iter()
                .filter(|c| {
                    self.is_ready_now(c, p)
                        && self
                            .health_of(&c.name)
                            .ready_since_ms
                            .is_none_or(|t| now_ms.saturating_sub(t) >= min_ready_ms)
                })
                .count();
            let old_live: Vec<&&Container> = old
                .iter()
                .filter(|c| !self.health_of(&c.name).draining)
                .collect();
            let replicas = p.replicas as usize;
            if new_ready >= replicas && old_live.is_empty() {
                kept.rollouts.insert(
                    key,
                    RolloutStatus {
                        state: RolloutStatus::DONE.into(),
                        ..record
                    },
                );
                continue;
            }
            // Decision 16: a rollout past its timeout, or whose new replica is in a crash loop, is
            // abandoned: its new replicas that are not ready go, the old ones keep serving, and the
            // failure says what the probes, the engine and the replica said last.
            let looping = self.crash_looping(&new, p).await;
            let timed_out =
                now_ms.saturating_sub(record.started_ms) >= u64::from(policy.timeout_s) * 1000;
            if looping.is_some() || timed_out {
                let (cause, what) = looping.map_or_else(
                    || {
                        (
                            RolloutStatus::TIMEOUT,
                            format!(
                                "{new_ready} of {replicas} new replica(s) ready after {} s",
                                policy.timeout_s
                            ),
                        )
                    },
                    |what| (RolloutStatus::CRASH_LOOP, what),
                );
                let failed = self.abandon(p, record, cause, &what).await;
                kept.rollouts.insert(key, failed);
                continue;
            }
            // Decision 16a: a new replica that cannot start fails the rollout at once.
            if let Err(e) = self
                .step(p, policy, &new, &old_live, new_ready, generation)
                .await
            {
                let ApplyError::Engine(engine) = &e else {
                    return Err(e);
                };
                let Some((cause, resource)) = crate::engine::cannot_start(engine) else {
                    return Err(e);
                };
                let what = format!(
                    "a new replica cannot start ({}): {engine}",
                    crate::engine::cause_text(cause, resource)
                );
                let failed = self.abandon(p, record, cause, &what).await;
                kept.rollouts.insert(key, failed);
            }
        }
        self.start_waiting(&processes, &containers, &kept, generation)
            .await?;
        self.keep(&kept);
        Ok(())
    }

    /// One rollout step for `p` (decisions 13-14): old replicas beyond what may be unavailable
    /// are drained, and new replicas start as room allows.
    async fn step(
        &self,
        p: &ProcessSpec,
        policy: ever_one_node_proto::runtime::RolloutSpec,
        new: &[&Container],
        old_live: &[&&Container],
        new_ready: usize,
        generation: u64,
    ) -> Result<(), ApplyError> {
        let replicas = p.replicas as usize;
        // Old replicas beyond what may be unavailable go, each drained first.
        let old_ready = old_live.iter().filter(|c| self.is_ready_now(c, p)).count();
        let floor = replicas.saturating_sub(policy.max_unavailable as usize);
        let mut surplus = (new_ready + old_ready).saturating_sub(floor);
        for c in old_live {
            if surplus == 0 {
                break;
            }
            surplus -= 1;
            self.drain(c, p);
        }
        // New replicas as room allows.
        let live_old = old_live.len().saturating_sub(
            (new_ready + old_ready)
                .saturating_sub(floor)
                .min(old_live.len()),
        );
        let room = (replicas + policy.surge() as usize).saturating_sub(new.len() + live_old);
        let missing: Vec<u32> = (0..p.replicas)
            .filter(|r| !new.iter().any(|c| c.name == p.container_name(*r)))
            .take(room)
            .collect();
        for replica in missing {
            self.start_replica(p, replica, generation).await?;
        }
        Ok(())
    }

    /// Abandons `record` (decision 16): the new replicas of `p` that are not ready go, the earlier
    /// definition keeps serving, and the failure says `what` happened and what the replica said
    /// last.
    async fn abandon(
        &self,
        p: &ProcessSpec,
        record: RolloutStatus,
        cause: &str,
        what: &str,
    ) -> RolloutStatus {
        // Afresh: a replica created but never started is one to remove too.
        let containers = self.engine.containers().await.unwrap_or_default();
        let new: Vec<&Container> = containers
            .iter()
            .filter(|c| self.of_process(c, p) && p.is_current(c))
            .collect();
        let evidence = self.evidence(&new, p).await;
        for c in new.iter().filter(|c| !self.is_ready_now(c, p)) {
            let _ = self.engine.stop(&c.id, p.stop_grace_s.unwrap_or(30)).await;
            let _ = remove(self.engine.as_ref(), c).await;
        }
        RolloutStatus {
            state: RolloutStatus::FAILED.into(),
            reason: Some(format!(
                "{what}; the earlier definition keeps serving{evidence}"
            )),
            cause: Some(cause.into()),
            ..record
        }
    }

    /// A new replica of `p` in a crash loop ([`CRASH_LOOP_RESTARTS`] restarts and not ready), in
    /// words; none when there is none.
    async fn crash_looping(&self, new: &[&Container], p: &ProcessSpec) -> Option<String> {
        for c in new.iter().filter(|c| !self.is_ready_now(c, p)) {
            let engine = self
                .engine
                .inspect(&c.id, p.home_network())
                .await
                .map_or(0, |i| i.restarts);
            let restarts = engine + self.health_of(&c.name).restarts;
            if restarts >= CRASH_LOOP_RESTARTS {
                return Some(format!(
                    "the new replica {} is in a crash loop ({restarts} restarts)",
                    c.name
                ));
            }
        }
        None
    }

    /// What a failed rollout's first new replica that is not ready said last: its readiness
    /// failures, its last exit and its last lines (decision 16), each after `; `.
    async fn evidence(&self, new: &[&Container], p: &ProcessSpec) -> String {
        use std::fmt::Write as _;
        let Some(c) = new.iter().find(|c| !self.is_ready_now(c, p)) else {
            return String::new();
        };
        let mut out = String::new();
        let health = self.health_of(&c.name);
        if p.readiness.is_some() && health.failures > 0 {
            let _ = write!(
                out,
                "; its readiness probe failed {} time(s) in a row",
                health.failures
            );
        }
        if c.state != "running"
            && let Some(code) = c.exit_code
        {
            let _ = write!(out, "; it last exited with {code}");
        }
        if let Ok(lines) = self.engine.logs(&c.id, None, Some(EVIDENCE_LINES)).await
            && !lines.is_empty()
        {
            let text: Vec<&str> = lines.iter().map(|l| l.text.trim_end()).collect();
            let mut joined = text.join(" | ");
            if joined.len() > EVIDENCE_MAX {
                let mut end = EVIDENCE_MAX;
                while !joined.is_char_boundary(end) {
                    end -= 1;
                }
                joined.truncate(end);
                joined.push('…');
            }
            let _ = write!(out, "; its last lines: {joined}");
        }
        out
    }

    /// Takes `c` out of the edge's upstreams, then stops and removes it in the background
    /// (decision 13): once the edge reports no request in flight to it, or when its grace ends,
    /// whichever is first; after the fixed drain when the edge cannot tell (or the node has no
    /// edge). The stop sends the process's stop signal, then kills after the grace.
    fn drain(&self, c: &Container, p: &ProcessSpec) {
        {
            let mut health = self
                .health
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            health.entry(c.name.clone()).or_default().draining = true;
        }
        let grace_s = p.stop_grace_s.unwrap_or(30);
        let source = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (engine, id, network, wait, scratch) = (
            self.engine.clone(),
            c.id.clone(),
            p.home_network().to_owned(),
            self.drain,
            has_scratch(c),
        );
        tokio::spawn(async move {
            let grace = std::time::Duration::from_secs(u64::from(grace_s));
            wait_drained(engine.as_ref(), &id, &network, source, wait, grace).await;
            if let Err(e) = engine.stop(&id, grace_s).await {
                tracing::warn!(container = %id, error = %e, "workloads: a replaced replica did not stop");
            }
            let removed = if scratch {
                engine.remove_with_scratch(&id).await
            } else {
                engine.remove(&id).await
            };
            if let Err(e) = removed {
                tracing::warn!(container = %id, error = %e, "workloads: a replaced replica was not removed");
            }
        });
    }

    async fn start_replica(
        &self,
        p: &ProcessSpec,
        replica: u32,
        generation: u64,
    ) -> Result<(), ApplyError> {
        let one = NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: Vec::new(),
            // The replica mounts what its process mounts: the volumes exist since the apply
            // that started the rollout (spec 034 / H13).
            processes: vec![ProcessSpec {
                replicas: replica + 1,
                ..p.clone()
            }],
            keep_images: Vec::new(),
            scope: None,
        };
        let plan = NodePlan {
            create: vec![p.container_name(replica)],
            ..NodePlan::default()
        };
        self.create_containers(&one, &plan).await
    }
}

/// Waits until the replica `id` serves nothing more (see [`Workloads::drain`]).
async fn wait_drained(
    engine: &dyn Engine,
    id: &str,
    network: &str,
    source: Option<Arc<dyn InFlight>>,
    wait: std::time::Duration,
    grace: std::time::Duration,
) {
    let started = tokio::time::Instant::now();
    let ip = match &source {
        Some(_) => engine.inspect(id, network).await.ok().and_then(|i| i.ip),
        None => None,
    };
    let (Some(source), Some(ip)) = (source, ip) else {
        tokio::time::sleep(wait.min(grace)).await;
        return;
    };
    // The edge stops sending to it within a refresh; what it sent before still runs.
    tokio::time::sleep(wait.min(EDGE_SWITCH).min(grace)).await;
    loop {
        match source.in_flight(&ip).await {
            Some(0) => return,
            None => {
                tokio::time::sleep(wait.min(grace).saturating_sub(started.elapsed())).await;
                return;
            }
            Some(_) if started.elapsed() >= grace => return,
            Some(_) => tokio::time::sleep(IN_FLIGHT_EVERY).await,
        }
    }
}

impl Workloads {
    /// Writes `certificate` into the process files that ask for it (spec H06 decision 10c),
    /// and keeps it in memory for replicas started later. A file whose content
    /// changes (a renewal) is rewritten in place, so the running process sees it. A container's
    /// pair is written all or nothing (`write_pair`): a part whose file is missing or refused
    /// leaves every part as it was. Once all of a container's files for the certificate are
    /// written, it gets its `on_renew` signal, once.
    pub async fn deliver(&self, certificate: &ever_one_edge_api::CertificateBundle) {
        if certificate.deliver_to.is_empty() {
            return;
        }
        {
            let mut held = self
                .delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for host in &certificate.hosts {
                held.insert(
                    host.clone(),
                    (certificate.chain_pem.clone(), certificate.key_pem.clone()),
                );
            }
        }
        let running = self.engine.containers().await.unwrap_or_default();
        let kept = self.kept.lock().await;
        for (container, spec) in by_container(&kept.desired) {
            let scoped = format!("{}/{}", spec.scope(), spec.process);
            let mut parts = Vec::new();
            let mut missing = Vec::new();
            let mut signal = None;
            for (i, f) in spec.files.iter().enumerate() {
                let Some(wanted) = &f.certificate else {
                    continue;
                };
                let asked = certificate
                    .deliver_to
                    .iter()
                    .any(|d| (d.process == spec.key() || d.process == scoped) && d.path == f.path);
                if !asked || !certificate.hosts.contains(&wanted.host) {
                    continue;
                }
                // The reload the pair asks for, whichever part names it: a part already
                // current still counts for the pair.
                signal = signal.or_else(|| wanted.signal.clone());
                let path = self.files_dir.join(&container).join(format!("file-{i}"));
                if !path.exists() {
                    missing.push(f.path.as_str());
                    continue;
                }
                let bytes = if wanted.key {
                    &certificate.key_pem
                } else {
                    &certificate.chain_pem
                };
                parts.push(Part {
                    file: &f.path,
                    path,
                    bytes: bytes.as_bytes(),
                });
            }
            if !missing.is_empty() {
                // A part's file is not there: the container's files are not written yet (they
                // get the certificate held above when they are), or it is gone while a running
                // container's mount still shows the old part. Either way no part is written, so
                // the files keep a pair that matches, and there is no reload. Only the second
                // is worth a word: some of the pair's files are there.
                if !parts.is_empty() {
                    for file in missing {
                        tracing::warn!(container = %container, file = %file, "a delivered certificate was not written: one of its files is missing, so no part of the pair was written, and no reload is sent");
                    }
                }
                continue;
            }
            // Both parts written, then one reload (H06 decision 10c): none while a part is not. A
            // held pair is written by the next delivery that finds all its files, and reloads then;
            // nothing triggers that delivery yet.
            match write_pair(&container, parts) {
                Pair::Current => {}
                Pair::Held => {
                    if let Some(signal) = &signal {
                        tracing::warn!(container = %container, signal = %signal, "a renewed certificate's reload is held: not all its files were written");
                    }
                }
                Pair::Written => {
                    if let Some(signal) = signal
                        && let Some(c) = running
                            .iter()
                            .find(|c| c.name == container && c.state == "running")
                        && let Err(e) = self.engine.signal(&c.id, &signal).await
                    {
                        tracing::warn!(container = %container, signal = %signal, error = %e, "a renewed certificate's reload was not signalled");
                    }
                }
            }
        }
    }
}

/// One part of a certificate's pair among a container's files: its path in the container, its
/// file here, and the content it should have.
struct Part<'a> {
    file: &'a str,
    path: std::path::PathBuf,
    bytes: &'a [u8],
}

/// What writing a container's pair came to.
enum Pair {
    /// Every part already had its content: nothing was written.
    Current,
    /// Every part that changed was written.
    Written,
    /// A part was not written.
    Held,
}

/// Writes a container's pair all or nothing (H06 decision 10c). Every part whose content changes is
/// opened first; one refused leaves every part as it was, so the files never hold half a pair,
/// which any reload would load: a restart, a crash, a server watching its files, or another
/// certificate's signal to the same container. The parts are then written in turn, up to the first
/// that fails (`write_in_turn`). A failed write can still leave half a pair, until a later delivery
/// writes it again, unless it is the first and failed before it changed anything.
fn write_pair(container: &str, parts: Vec<Part<'_>>) -> Pair {
    let changed: Vec<Part<'_>> = parts
        .into_iter()
        .filter(|p| !std::fs::read(&p.path).is_ok_and(|now| now == p.bytes))
        .collect();
    if changed.is_empty() {
        return Pair::Current;
    }
    let mut opened = Vec::with_capacity(changed.len());
    for part in changed {
        match Rewrite::open(&part.path) {
            Ok(rewrite) => opened.push((part, rewrite)),
            Err(e) => {
                // What was opened gets its permissions back as it is dropped.
                tracing::warn!(container = %container, file = %part.file, error = %e, "a delivered certificate was not written: one of its files was refused, so no part of the pair was written");
                return Pair::Held;
            }
        }
    }
    let writes = opened
        .into_iter()
        .map(|(part, rewrite)| (part.file, move || rewrite.write(part.bytes)))
        .collect();
    write_in_turn(container, writes)
}

/// Runs a pair's writes in turn and stops at the first that fails: the parts after it keep their
/// content, and get their permissions back as they are dropped. The old pair stays whole only when
/// the first write fails before it changes anything (its truncate refused). A later write that
/// fails leaves the parts before it new and the rest old, and one that fails midway leaves its part
/// broken: half a pair either way, until the next delivery writes whatever differs.
fn write_in_turn<F>(container: &str, writes: Vec<(&str, F)>) -> Pair
where
    F: FnOnce() -> std::io::Result<()>,
{
    for (file, write) in writes {
        if let Err(e) = write() {
            tracing::warn!(container = %container, file = %file, error = %e, "a delivered certificate was not written: writing one of its files failed, so the parts after it were not written");
            return Pair::Held;
        }
    }
    Pair::Written
}

/// Each replica's container name to its process.
fn by_container(desired: &[ProcessSpec]) -> BTreeMap<String, &ProcessSpec> {
    desired
        .iter()
        .flat_map(|p| (0..p.replicas).map(move |r| (p.container_name(r), p)))
        .collect()
}

impl Workloads {
    fn health_of(&self, name: &str) -> Health {
        self.health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// The networks of the processes an upstream names (`key`, as for [`Self::addresses`]), as One
    /// wants them (spec 088: the environments whose internal networks the app gateway joins),
    /// each once and in order. A key with its environment names one process; one without it
    /// (`<resource>/<process>`) names that process in every environment that runs it, so it can
    /// name several. It reads only what One sent, so it cannot fail.
    pub async fn networks_of(&self, key: &str) -> Vec<String> {
        let kept = self.kept.lock().await;
        let networks: BTreeSet<&str> = kept
            .desired
            .iter()
            .filter(|p| named(p, key))
            .map(|p| p.network.as_str())
            .collect();
        networks.into_iter().map(str::to_owned).collect()
    }

    /// The names of the containers of the process `key` on `network` (as for
    /// [`Self::networks_of`]), of any definition, running or not (spec 088: those the app
    /// gateway's internal network of `network` takes). Only definitions on `network` count, so a
    /// key without its environment never brings another environment's containers.
    ///
    /// # Errors
    /// The engine does not answer (never an empty list for it: the gateway would take the apps
    /// off its networks).
    pub async fn containers_of(
        &self,
        key: &str,
        network: &str,
    ) -> Result<Vec<String>, EngineError> {
        let containers = self.engine.containers().await?;
        let kept = self.kept.lock().await;
        let mut names: Vec<String> = containers
            .into_iter()
            .filter(|c| {
                kept.desired
                    .iter()
                    .any(|p| named(p, key) && p.network == network && self.of_process(c, p))
            })
            .map(|c| c.name)
            .collect();
        names.sort();
        Ok(names)
    }

    /// The addresses (`ip:port`) of the replicas of the process `key` (`<resource>/<process>`, or
    /// `<environment>/<resource>/<process>` as One's edge states name it, unambiguous when a
    /// resource runs in two environments on one node) that run and are ready (one without a readiness probe is ready once it runs), of any
    /// definition while a rollout runs and not being drained: the edge's upstreams (spec 027 /
    /// H06 decisions 2 and 3). None when the engine does not answer.
    pub async fn addresses(&self, key: &str, port: u16) -> Vec<String> {
        let Ok(containers) = self.engine.containers().await else {
            return Vec::new();
        };
        let kept = self.kept.lock().await;
        let specs = by_container(&kept.desired);
        let mut out = Vec::new();
        for c in containers
            .iter()
            .filter(|c| managed(&c.labels) && c.state == "running")
        {
            // A replica of an earlier definition serves until it is drained (decision 13).
            let Some(spec) = specs
                .get(c.name.as_str())
                .copied()
                .or_else(|| kept.desired.iter().find(|p| self.of_process(c, p)))
            else {
                continue;
            };
            let health = self.health_of(&c.name);
            let named = spec.key() == key || format!("{}/{}", spec.scope(), spec.process) == key;
            if !named || health.draining || (spec.readiness.is_some() && !health.ready) {
                continue;
            }
            if let Ok(found) = self.engine.inspect(&c.id, spec.home_network()).await
                && let Some(ip) = found.ip
            {
                out.push(format!("{ip}:{port}"));
            }
        }
        out.sort();
        out
    }

    /// Runs the probes that are due (all of them with `force`) on the running managed containers
    /// (decision 8): readiness decides whether a replica serves; `failure_threshold` liveness
    /// failures in a row restart it. The engine's restart policy restarts a replica that exits,
    /// with its own back-off.
    ///
    /// # Errors
    /// The engine's.
    pub async fn supervise(&self, now_ms: u64, force: bool) -> Result<(), EngineError> {
        let containers = self.engine.containers().await?;
        let desired = self.kept.lock().await.desired.clone();
        let specs = by_container(&desired);
        let mut checked = BTreeMap::new();
        for c in containers.iter().filter(|c| managed(&c.labels)) {
            let Some(spec) = specs.get(c.name.as_str()) else {
                // A replica of an earlier definition during a rollout keeps what its own probes
                // said last (and its drain); it is not probed with the new definition's probes.
                if desired.iter().any(|p| self.of_process(c, p)) {
                    let mut health = self.health_of(&c.name);
                    if c.state != "running" {
                        health.ready = false;
                        health.ready_since_ms = None;
                    }
                    checked.insert(c.name.clone(), health);
                }
                continue;
            };
            let mut health = self.health_of(&c.name);
            if c.state != "running" {
                health.ready = false;
                health.ready_since_ms = None;
                checked.insert(c.name.clone(), health);
                continue;
            }
            if spec.readiness.is_none() && health.ready_since_ms.is_none() {
                health.ready_since_ms = Some(now_ms);
            }
            // The address only when a probe is due: one engine call per probe run.
            let ready_due = spec
                .readiness
                .as_ref()
                .is_some_and(|p| due(p.period_s, health.checked_ms, now_ms, force));
            let live_due = spec
                .liveness
                .as_ref()
                .is_some_and(|p| due(p.period_s, health.live_checked_ms, now_ms, force));
            let ip = if ready_due || live_due {
                self.engine.inspect(&c.id, spec.home_network()).await?.ip
            } else {
                None
            };
            if let Some(probe) = spec.readiness.as_ref().filter(|_| ready_due) {
                health.checked_ms = now_ms;
                if self.engine.probe(c, ip.as_deref(), probe).await {
                    if !health.ready {
                        health.ready_since_ms = Some(now_ms);
                    }
                    health.ready = true;
                    health.failures = 0;
                } else {
                    health.failures += 1;
                    if health.failures >= probe.failure_threshold.max(1) {
                        health.ready = false;
                    }
                }
            }
            if let Some(probe) = spec.liveness.as_ref().filter(|_| live_due) {
                health.live_checked_ms = now_ms;
                if self.engine.probe(c, ip.as_deref(), probe).await {
                    health.live_failures = 0;
                } else {
                    health.live_failures += 1;
                    if health.live_failures >= probe.failure_threshold.max(1) {
                        tracing::warn!(container = %c.name, "workloads: liveness failed; restarting");
                        self.engine.stop(&c.id, 10).await?;
                        self.engine.start(&c.id).await?;
                        health.restarts += 1;
                        health.live_failures = 0;
                        health.ready = false;
                    }
                }
            }
            checked.insert(c.name.clone(), health);
        }
        *self
            .health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = checked;
        Ok(())
    }
}

impl Workloads {
    /// Lines of one workload's processes, from the engine (decision 12): ordered by
    /// [`LogCursor`], after `after` or the last `tail`, at most `limit`
    /// ([`LogRange::MAX`] at most).
    ///
    /// # Errors
    /// The engine's.
    pub async fn logs(&self, range: &LogRange) -> Result<Vec<NodeLogLine>, EngineError> {
        let scope = [range.scope.clone()];
        let after = range.after.as_deref().and_then(LogCursor::parse);
        let limit = range.limit.clamp(1, LogRange::MAX) as usize;
        let mut lines: Vec<(LogCursor, NodeLogLine)> = Vec::new();
        for c in self.engine.containers().await? {
            if !managed(&c.labels) || !covers(Some(&scope), &c.labels) {
                continue;
            }
            let process = c.labels.get(LABEL_PROCESS).cloned().unwrap_or_default();
            let replica: u32 = c
                .labels
                .get(LABEL_REPLICA)
                .and_then(|r| r.parse().ok())
                .unwrap_or(0);
            if range.process.as_ref().is_some_and(|p| p != &process)
                || range.replica.is_some_and(|r| r != replica)
            {
                continue;
            }
            // From the cursor's second on (the engine counts in seconds), or the last lines.
            let since_s = after.map(|a| a.at_ns / 1_000_000_000);
            let tail = after.is_none().then_some(LogRange::MAX);
            let container = name_hash(&c.name);
            let mut seq = 0;
            let mut last_ns = None;
            for line in self.engine.logs(&c.id, since_s, tail).await? {
                seq = if last_ns == Some(line.at_ns) {
                    seq + 1
                } else {
                    0
                };
                last_ns = Some(line.at_ns);
                let cursor = LogCursor {
                    at_ns: line.at_ns,
                    replica,
                    seq,
                    container,
                };
                lines.push((
                    cursor,
                    NodeLogLine {
                        cursor: cursor.text(),
                        process: process.clone(),
                        replica,
                        stderr: line.stderr,
                        at_ns: line.at_ns,
                        text: line.text,
                    },
                ));
            }
        }
        lines.sort_by_key(|(cursor, _)| *cursor);
        let mut lines: Vec<NodeLogLine> = if let Some(a) = after {
            lines
                .into_iter()
                .filter(|(cursor, _)| *cursor > a)
                .map(|(_, l)| l)
                .collect()
        } else {
            let skip = range
                .tail
                .map_or(0, |t| lines.len().saturating_sub(t as usize));
            lines.into_iter().skip(skip).map(|(_, l)| l).collect()
        };
        lines.truncate(limit);
        Ok(lines)
    }
}

/// A hash of what a workload's observation says (its generation and drift left out: they change
/// without the workload changing).
fn observed_hash(observed: &NodeObserved) -> String {
    let value = json!({
        "containers": observed.containers,
        "desired": observed.desired.iter().map(|p| (&p.process, &p.spec_hash, p.replicas)).collect::<Vec<_>>(),
    });
    let digest = ring::digest::digest(&ring::digest::SHA256, value.to_string().as_bytes());
    crate::update::hex(digest.as_ref())
}

impl Workloads {
    /// The workloads whose observation changed since it was last pushed, or all of them with
    /// `snapshot` (decision 12a: state changes as they happen, a full snapshot every five
    /// minutes). A workload that no longer runs is pushed once, empty, then forgotten.
    ///
    /// # Errors
    /// The engine's.
    pub async fn changes(&self, snapshot: bool) -> Result<Vec<WorkloadsObserved>, EngineError> {
        let scopes: BTreeSet<String> = {
            let kept = self.kept.lock().await;
            kept.desired.iter().map(ProcessSpec::scope).collect()
        };
        let previous: BTreeMap<String, String> = self
            .pushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut out = Vec::new();
        let mut now = BTreeMap::new();
        for scope in scopes
            .iter()
            .chain(previous.keys().filter(|k| !scopes.contains(*k)))
        {
            let observed = self.observe(Some(std::slice::from_ref(scope))).await?;
            let hash = observed_hash(&observed);
            let gone = !scopes.contains(scope);
            if snapshot || previous.get(scope) != Some(&hash) {
                out.push(WorkloadsObserved {
                    scope: scope.clone(),
                    hash: hash.clone(),
                    observed,
                });
            }
            if !gone {
                now.insert(scope.clone(), hash);
            }
        }
        *self
            .pushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = now;
        Ok(out)
    }
}

/// Gives a file its mode and owner (unix; elsewhere the mode stays read-only for the owner).
#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        reason = "the mode and owner are unix's: elsewhere nothing can fail"
    )
)]
fn own(path: &std::path::Path, f: &FileSpec) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(f.mode & 0o7777))?;
        if f.uid.is_some() || f.gid.is_some() {
            std::os::unix::fs::chown(path, f.uid, f.gid)?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, f);
    Ok(())
}

/// A file opened to be rewritten in place: the same file, so a container's bind mount of it sees
/// the new content (never a new file renamed over it, and never a file created where one is
/// missing). Opening changes no content. A file its owner may not write, such as a
/// certificate's chain (0o444), is made writable by its owner while it is open, and gets its
/// exact permissions back after the write, or when it is dropped unwritten: an agent that owns
/// the file but is not root may not write it otherwise. A file the agent does not own (a
/// `FileSpec.uid` naming another user) is not covered: the owner's write bit does not let the
/// agent write it, so only an agent that may write any file (root) rewrites it.
struct Rewrite {
    path: std::path::PathBuf,
    file: std::fs::File,
    /// The permissions to give back, when they were changed for the write.
    restore: Option<std::fs::Permissions>,
}

impl Rewrite {
    fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let before = std::fs::metadata(path)?.permissions();
        let restore = if owner_may_write(&before) {
            None
        } else {
            std::fs::set_permissions(path, writable_by_owner(&before))?;
            Some(before)
        };
        // Neither `create` nor `truncate`: a file that went away is not made again, and
        // nothing changes until every part of the pair is open.
        let file = std::fs::OpenOptions::new().write(true).open(path);
        let path = path.to_owned();
        match file {
            Ok(file) => Ok(Self {
                path,
                file,
                restore,
            }),
            Err(e) => {
                // A failure to give the permissions back is logged; the open's error is the one.
                Self::given_back(&path, restore);
                Err(e)
            }
        }
    }

    /// Replaces the file's content with `bytes`, then gives back its permissions. Only the write's
    /// failure is an error: once the content is written, the file holds what was asked, and the
    /// pair's reload must follow. A permission not given back is logged, and the file keeps its
    /// owner's write bit.
    fn write(mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        let written = self
            .file
            .set_len(0)
            .and_then(|()| self.file.write_all(bytes));
        Self::given_back(&self.path, self.restore.take());
        written
    }

    /// Gives `path` back the permissions it had, when they were changed. A failure is logged:
    /// nothing else can be done with it.
    fn given_back(path: &std::path::Path, restore: Option<std::fs::Permissions>) {
        if let Some(before) = restore
            && let Err(e) = std::fs::set_permissions(path, before)
        {
            tracing::warn!(file = %path.display(), error = %e, "a rewritten file's permissions were not given back");
        }
    }
}

impl Drop for Rewrite {
    /// Not written (another part of the pair was refused, or a write before it failed): its
    /// permissions go back.
    fn drop(&mut self) {
        Self::given_back(&self.path, self.restore.take());
    }
}

/// Whether the owner may write a file with these permissions: the owner's write bit on unix (a
/// mode such as 0o464 is not `readonly()`, yet its owner may not write it), the read-only
/// attribute elsewhere.
fn owner_may_write(permissions: &std::fs::Permissions) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        permissions.mode() & 0o200 != 0
    }
    #[cfg(not(unix))]
    {
        !permissions.readonly()
    }
}

/// These permissions with the owner allowed to write, and nothing else changed.
fn writable_by_owner(permissions: &std::fs::Permissions) -> std::fs::Permissions {
    let mut writable = permissions.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        writable.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "not unix: this clears the file's read-only attribute, nothing else"
    )]
    writable.set_readonly(false);
    writable
}

/// The images a prune leaves at `now`: the keep sets (the current release and the rollback set of
/// each workload on the node), what the processes last applied run, and what was pulled ahead of a
/// rollout and has not expired.
fn kept_through_prune(kept: &Kept, now: u64) -> BTreeSet<String> {
    kept.keep
        .values()
        .flatten()
        .cloned()
        .chain(kept.desired.iter().map(|p| p.image.clone()))
        .chain(
            kept.ahead
                .iter()
                .filter(|(_, until)| **until > now)
                .map(|(image, _)| image.clone()),
        )
        .collect()
}

/// The engine ids of the local-mode references among `refs` (spec 032 / H11 decision 29): a
/// local image is known to the engine by its id, never by the reference a release names.
fn local_ids(refs: &BTreeSet<String>) -> BTreeSet<String> {
    refs.iter()
        .filter_map(|r| ever_one_node_proto::runtime::local_image_id(r))
        .collect()
}

/// The share of the engine's disk in use above which the agent prunes (decision 20).
pub const PRUNE_ABOVE_PCT: u64 = 80;

/// How often the agent prunes whatever the disk says (decision 20: weekly).
pub const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_hours(7 * 24);

impl Workloads {
    /// Removes the images nothing needs (decision 20), oldest first. Only an image an apply named
    /// is ever removed (a person's own images stay), and it is kept when a keep set names it (the
    /// current release and the rollback set of each workload on the node), when a process last
    /// applied runs it, or when any container (the person's own too) uses it. An image the engine
    /// refuses to remove is left. The removed references.
    ///
    /// # Errors
    /// The engine's listing.
    pub async fn prune(&self) -> Result<Vec<String>, EngineError> {
        let (keep, ours): (BTreeSet<String>, BTreeSet<String>) = {
            let mut kept = self.kept.lock().await;
            let now = now_ms();
            let before = kept.ahead.len();
            kept.ahead.retain(|_, until| *until > now);
            if kept.ahead.len() != before {
                self.keep(&kept);
            }
            (kept_through_prune(&kept, now), kept.images.clone())
        };
        let used: BTreeSet<String> = self
            .engine
            .containers()
            .await?
            .into_iter()
            .map(|c| c.image)
            .collect();
        let mut images = self.engine.images().await?;
        images.sort_by_key(|i| i.created_s);
        let (keep_ids, our_ids) = (local_ids(&keep), local_ids(&ours));
        let mut removed = Vec::new();
        for image in images {
            let needed = used.contains(&image.id)
                || keep_ids.contains(&image.id)
                || image
                    .references
                    .iter()
                    .any(|r| keep.contains(r) || used.contains(r));
            let named =
                our_ids.contains(&image.id) || image.references.iter().any(|r| ours.contains(r));
            if needed || !named {
                continue;
            }
            match self.engine.remove_image(&image.id).await {
                Ok(()) => {
                    // A local image's release reference goes with it too.
                    let local: Vec<String> = ours
                        .iter()
                        .filter(|r| {
                            ever_one_node_proto::runtime::local_image_id(r).as_ref()
                                == Some(&image.id)
                        })
                        .cloned()
                        .collect();
                    removed.extend(image.references);
                    removed.extend(local);
                }
                Err(e) => {
                    tracing::info!(image = %image.id, error = %e, "workloads: an image was left");
                }
            }
        }
        if !removed.is_empty() {
            let mut kept = self.kept.lock().await;
            for r in &removed {
                kept.images.remove(r);
            }
            self.keep(&kept);
        }
        Ok(removed)
    }
}

/// One image of the node's inventory (A-H05-17).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImageEntry {
    /// The engine's id.
    pub id: String,
    /// Its references.
    pub references: Vec<String>,
    /// When it was created (seconds since the epoch).
    pub created_s: i64,
    /// Its size on disk, in bytes.
    pub size_bytes: u64,
    /// The containers that use it, managed or not.
    pub used_by: Vec<String>,
    /// A keep set names it, or a process last applied runs it (a prune leaves it).
    pub kept: bool,
    /// An apply named it (the node's own; a prune may remove it once nothing keeps it).
    pub managed: bool,
}

impl Workloads {
    /// The node's images: every image the engine holds, with the containers that use it and whether
    /// the prune keeps it.
    ///
    /// # Errors
    /// The engine's listing.
    pub async fn images(&self) -> Result<Vec<ImageEntry>, EngineError> {
        let (keep, ours): (BTreeSet<String>, BTreeSet<String>) = {
            let kept = self.kept.lock().await;
            (kept_through_prune(&kept, now_ms()), kept.images.clone())
        };
        let containers = self.engine.containers().await?;
        let mut out: Vec<ImageEntry> = self
            .engine
            .images()
            .await?
            .into_iter()
            .map(|image| {
                let named =
                    |set: &BTreeSet<String>| image.references.iter().any(|r| set.contains(r));
                let used_by = containers
                    .iter()
                    .filter(|c| c.image == image.id || image.references.contains(&c.image))
                    .map(|c| c.name.clone())
                    .collect();
                ImageEntry {
                    kept: named(&keep),
                    managed: named(&ours),
                    id: image.id,
                    references: image.references,
                    created_s: image.created_s,
                    size_bytes: image.size_bytes,
                    used_by,
                }
            })
            .collect();
        out.sort_by_key(|i| std::cmp::Reverse(i.created_s));
        Ok(out)
    }
}

/// `images.list`: no payload, answer `{ "images": [ImageEntry] }`.
pub struct ImagesList(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for ImagesList {
    async fn handle(&self, _command: &Command) -> Outcome {
        match self.0.images().await {
            Ok(images) => Outcome::Ok {
                value: json!({ "images": images }),
            },
            Err(e) => engine_failure(&e),
        }
    }
}

/// `images.prepull`: payload [`Prepull`], answer [`PrepullAnswer`] at once; the pulls go on in the
/// background.
pub struct ImagesPrepull(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for ImagesPrepull {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(ask) = serde_json::from_value::<Prepull>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a pre-pull");
        };
        if ask.images.len() > PREPULL_MAX {
            return Outcome::error(
                ErrorCode::INVALID,
                format!("a pre-pull names at most {PREPULL_MAX} images"),
            );
        }
        let answer = self.0.prepull(ask).await;
        Outcome::Ok {
            value: serde_json::to_value(answer).unwrap_or_default(),
        }
    }
}

/// A run's container from an image (by digest), on the environment's network.
fn run_from_image(
    start: &ever_one_node_proto::run::RunStart,
    name: &str,
) -> Result<ContainerSpec, String> {
    let ever_one_node_proto::run::RunTemplate::Image(image) = &start.template else {
        return Err("a run names a process or an image".into());
    };
    Ok(ContainerSpec {
        name: name.to_owned(),
        image: image.clone(),
        entrypoint: Vec::new(),
        args: Vec::new(),
        env: BTreeMap::new(),
        labels: BTreeMap::new(),
        network: ever_one_node_proto::runtime::network_name(&start.project, &start.environment),
        alias: name.to_owned(),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: None,
        limits: ever_one_node_proto::runtime::Limits::default(),
        restart: Restart::Never,
        runtime: ever_one_node_proto::runtime::RuntimeSpec::default(),
        throttles: Vec::new(),
        mounts: Vec::new(),
    })
}

/// Whether the disk `(total, free)` MiB is above [`PRUNE_ABOVE_PCT`] in use.
#[must_use]
pub fn under_pressure(space: Option<(u64, u64)>) -> bool {
    space.is_some_and(|(total, free)| {
        total > 0 && total.saturating_sub(free) * 100 >= total * PRUNE_ABOVE_PCT
    })
}

/// `logs.range`: payload [`LogRange`], answer `{ "lines": [NodeLogLine] }`.
pub struct LogsRange(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for LogsRange {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(range) = serde_json::from_value::<LogRange>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a log range");
        };
        match self.0.logs(&range).await {
            Ok(lines) => Outcome::Ok {
                value: json!({ "lines": lines }),
            },
            Err(e) => engine_failure(&e),
        }
    }
}

/// Whether a stopped container should run: its process restarts always, or on failure and it
/// failed.
fn wants_running(state: &NodeState, c: &Container) -> bool {
    if !matches!(c.state.as_str(), "exited" | "created" | "dead") {
        return false;
    }
    let Some(process) = state
        .processes
        .iter()
        .find(|p| (0..p.replicas).any(|r| p.container_name(r) == c.name))
    else {
        return false;
    };
    match process.restart {
        Restart::Always => true,
        Restart::OnFailure => c.exit_code.is_some_and(|code| code != 0),
        Restart::Never => false,
    }
}

fn observed(c: &Container) -> ObservedContainer {
    let label = |k: &str| c.labels.get(k).cloned().unwrap_or_default();
    ObservedContainer {
        name: c.name.clone(),
        key: format!("{}/{}", label(LABEL_RESOURCE), label(LABEL_PROCESS)),
        replica: label(LABEL_REPLICA).parse().unwrap_or(0),
        release: label(LABEL_RELEASE),
        template: c.labels.get(LABEL_TEMPLATE).cloned(),
        environment: label(LABEL_ENVIRONMENT),
        state: c.state.clone(),
        exit_code: c.exit_code,
        image: c.image.clone(),
        ready: None,
        restarts: 0,
        oom_killed: false,
        root: c.labels.get(LABEL_ROOT).is_some_and(|v| v == "true"),
        spec_hash: c.labels.get(LABEL_SPEC).cloned(),
        draining: false,
        networks: c.networks.clone(),
        aliases: Vec::new(),
    }
}

fn engine_failure(e: &EngineError) -> Outcome {
    let phase = match e {
        EngineError::ImagePull(_) => "pull",
        EngineError::Unreachable(_) => "engine",
        _ => "apply",
    };
    let mut failure = Failure::new(phase, "fix the cause and send the same desired state again");
    // Decision 16a: a cause the agent can name before any probe is typed.
    if let Some((cause, resource)) = crate::engine::cannot_start(e) {
        failure.cause = Some(cause.to_owned());
        failure.resource = resource.map(str::to_owned);
    }
    Outcome::failed(e.to_string(), failure)
}

/// `apply`: payload `{ "state": NodeState, "plan_only": bool }` (a task by the catalogue).
pub struct Apply(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for Apply {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(state) = serde_json::from_value::<NodeState>(command.payload["state"].clone())
        else {
            return Outcome::error(ErrorCode::INVALID, "`state` is the node's desired state");
        };
        if command.payload["plan_only"].as_bool().unwrap_or(false) {
            return match self.0.plan(&state).await {
                Ok(plan) => Outcome::Ok {
                    value: json!({ "plan": plan, "applied": false }),
                },
                Err(e) => engine_failure(&e),
            };
        }
        match self.0.apply(&state).await {
            Ok(plan) => Outcome::Ok {
                value: json!({ "plan": plan, "applied": true, "generation": state.generation }),
            },
            Err(ApplyError::Stale { got, last }) => Outcome::error(
                ErrorCode::CONFLICT,
                format!("generation {got} is older than {last}, the last one applied"),
            ),
            Err(e @ (ApplyError::OutOfScope(_) | ApplyError::Job(_) | ApplyError::Names(_))) => {
                Outcome::error(ErrorCode::INVALID, e.to_string())
            }
            Err(e @ (ApplyError::Secret(_) | ApplyError::Volume(_))) => {
                Outcome::error(ErrorCode::FAILED, e.to_string())
            }
            Err(ApplyError::Engine(e)) => engine_failure(&e),
        }
    }

    async fn run_task(&self, command: &Command, _task: &TaskContext) -> Outcome {
        self.handle(command).await
    }
}

/// `jobs.suspend`: payload [`JobsSuspend`], answer `{ "taken": bool }` (`false` when an apply
/// newer than it holds the set already).
pub struct SuspendJobs(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for SuspendJobs {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(ask) = serde_json::from_value::<JobsSuspend>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a jobs suspension");
        };
        Outcome::Ok {
            value: json!({ "taken": self.0.suspend(&ask).await }),
        }
    }
}

/// `observe`: payload `{ "scope": [scope keys] }` (absent: the whole node).
pub struct Observe(pub Arc<Workloads>);

#[async_trait]
impl CommandHandler for Observe {
    async fn handle(&self, command: &Command) -> Outcome {
        let scope: Option<Vec<String>> = match command.payload.get("scope") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => match serde_json::from_value(v.clone()) {
                Ok(keys) => Some(keys),
                Err(_) => {
                    return Outcome::error(ErrorCode::INVALID, "`scope` is a list of scope keys");
                }
            },
        };
        match self.0.observe(scope.as_deref()).await {
            Ok(observed) => Outcome::Ok {
                value: serde_json::to_value(observed).unwrap_or_default(),
            },
            Err(e) => engine_failure(&e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_node_proto::runtime::{
        NodeObserved, NodeState, ProcessSpec, RolloutSpec, RolloutStatus, Strategy,
        app_network_name, network_name,
    };

    use super::{ApplyError, ProcessSpecExt, Workloads};
    use crate::engine::{EngineError, FakeEngine};

    /// Spec 032 decision 29: a local image's release reference is its engine id to a prune.
    #[test]
    fn a_local_reference_is_its_engine_id_to_a_prune() {
        let hex = "b".repeat(64);
        let refs = std::collections::BTreeSet::from([
            format!("ever.local/ws_1/web@sha256:{hex}"),
            format!("ghcr.io/acme/web@sha256:{hex}"),
        ]);
        assert_eq!(
            super::local_ids(&refs),
            std::collections::BTreeSet::from([format!("sha256:{hex}")])
        );
    }

    fn process(resource: &str, release: &str, env: &str, replicas: u32) -> ProcessSpec {
        ProcessSpec {
            volumes: Vec::new(),
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: env.into(),
            resource: resource.into(),
            process: "web".into(),
            release: release.into(),
            image: format!("ghcr.io/acme/web@sha256:{release}"),
            command: vec![],
            args: vec![],
            env: std::collections::BTreeMap::default(),
            ports: vec![],
            limits: ever_one_node_proto::runtime::Limits::default(),
            restart: ever_one_node_proto::runtime::Restart::default(),
            user: None,
            template: None,
            spec_hash: None,
            replicas,
            network: network_name("prj_1", env),
            extra_networks: Vec::new(),
            app_aliases: Vec::new(),
            app_only: false,
            aliases: Vec::new(),
            readiness: None,
            liveness: None,
            runtime: None,
            rollout: None,
            stop_grace_s: None,
            depends_on: Vec::new(),
            secret_env: Vec::new(),
            metrics: None,
            files: Vec::new(),
        }
    }

    fn state(generation: u64, processes: Vec<ProcessSpec>) -> NodeState {
        NodeState {
            inline_volumes: Vec::new(),
            jobs: Vec::new(),
            volumes: Vec::new(),
            generation,
            networks: vec![],
            processes,
            keep_images: vec![],
            scope: None,
        }
    }

    /// A-H05-6 and decision 5: an apply creates the replicas on their environment's network,
    /// a new release replaces them, and the person's own containers survive every apply.
    #[tokio::test]
    async fn an_apply_runs_the_desired_state_and_never_touches_the_persons_containers() {
        let engine = Arc::new(FakeEngine::new());
        engine.add_foreign("my-db", &[]);
        engine.add_foreign("ever-looks-managed", &[("ever.resource", "x")]);
        let w = Workloads::new(engine.clone(), None);

        let plan = w
            .apply(&state(1, vec![process("res_a", "rel_1", "prod", 2)]))
            .await
            .unwrap();
        assert_eq!(plan.create.len(), 2);
        assert_eq!(plan.networks_create, ["ever-prj_1-prod"]);
        let observed = w.observe(None).await.unwrap();
        assert_eq!(
            observed.containers.len(),
            2,
            "only managed containers are observed"
        );
        assert!(
            observed
                .containers
                .iter()
                .all(|c| c.state == "running" && c.key == "res_a/web")
        );

        // The same state again changes nothing (idempotent retries).
        let _ = engine.take_calls();
        let again = w
            .apply(&state(1, vec![process("res_a", "rel_1", "prod", 2)]))
            .await
            .unwrap();
        assert!(again.is_empty(), "{again:?}");
        assert!(engine.take_calls().is_empty());

        // A new release under `recreate`: new replicas, the old ones removed at once; the
        // environment's network stays.
        let mut rel_2 = process("res_a", "rel_2", "prod", 2);
        rel_2.rollout = Some(RolloutSpec {
            strategy: Strategy::Recreate,
            ..RolloutSpec::default()
        });
        let next = w.apply(&state(2, vec![rel_2])).await.unwrap();
        assert_eq!((next.create.len(), next.remove.len()), (2, 2));
        assert!(next.networks_remove.is_empty());

        // Everything removed: the managed network goes too; the person's containers stay.
        let empty = w.apply(&state(3, vec![])).await.unwrap();
        assert_eq!(empty.remove.len(), 2);
        assert_eq!(empty.networks_remove, ["ever-prj_1-prod"]);
        let left: Vec<String> = {
            use crate::engine::Engine as _;
            engine
                .containers()
                .await
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(left, ["my-db", "ever-looks-managed"]);
    }

    /// Spec 026 / H05 decision 5: a replica made before its process answered on its resource's
    /// host joins its network again by it, at its address and with no restart; a new replica
    /// answers by it from its start; nothing happens twice. An engine that refuses the old
    /// address gives another, which the apply's plan reports, and the replica is back on its
    /// network either way.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one story: made before its host, moved onto it, then moved at another address"
    )]
    async fn a_running_replica_answers_on_its_host_without_a_restart() {
        use crate::engine::Engine as _;

        async fn ids(engine: &FakeEngine) -> Vec<(String, String)> {
            let mut all: Vec<(String, String)> = engine
                .containers()
                .await
                .unwrap()
                .into_iter()
                .map(|c| (c.name, c.id))
                .collect();
            all.sort();
            all
        }
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let web = process("res_a", "rel_1", "prod", 2);
        let host = "web.prod.internal".to_owned();
        let mut api = process("res_b", "rel_1", "prod", 1);
        api.aliases = vec!["api.prod.internal".into()];
        w.apply(&state(1, vec![web.clone(), api.clone()]))
            .await
            .unwrap();
        // A new replica answers by its host from its start.
        let made = engine.spec(&api.container_name(0)).unwrap();
        assert_eq!(made.aliases, ["api.prod.internal"]);
        let first = ids(&engine).await;
        let aliases_of = |o: &NodeObserved, container: &str| {
            o.containers
                .iter()
                .find(|c| c.name == container)
                .map(|c| c.aliases.clone())
                .unwrap()
        };
        let observed = w.observe(None).await.unwrap();
        assert_eq!(aliases_of(&observed, &web.container_name(0)), ["web"]);
        let _ = engine.take_calls();

        let mut named = web.clone();
        named.aliases = vec![host.clone()];
        let plan = w
            .apply(&state(2, vec![named.clone(), api.clone()]))
            .await
            .unwrap();
        assert!(plan.create.is_empty() && plan.remove.is_empty(), "{plan:?}");
        let rejoined: Vec<(&str, &str, Option<&str>)> = plan
            .rejoined
            .iter()
            .map(|r| {
                (
                    r.container.as_str(),
                    r.network.as_str(),
                    r.new_address.as_deref(),
                )
            })
            .collect();
        let (one, two) = (named.container_name(0), named.container_name(1));
        assert_eq!(
            rejoined,
            [
                (one.as_str(), "ever-prj_1-prod", None),
                (two.as_str(), "ever-prj_1-prod", None)
            ]
        );
        let calls = engine.take_calls();
        assert!(
            !calls.iter().any(|c| c.starts_with("create ")
                || c.starts_with("remove ")
                || c.starts_with("stop ")
                || c.starts_with("start ")),
            "{calls:?}"
        );
        let rejoins: Vec<&String> = calls.iter().filter(|c| c.starts_with("rejoin ")).collect();
        assert_eq!(
            rejoins,
            [
                &format!("rejoin {one} on ever-prj_1-prod as web, {host}"),
                &format!("rejoin {two} on ever-prj_1-prod as web, {host}"),
            ]
        );
        assert_eq!(ids(&engine).await, first, "no replica was replaced");
        let observed = w.observe(None).await.unwrap();
        assert_eq!(aliases_of(&observed, &one), ["web", host.as_str()]);
        assert!(observed.containers.iter().all(|c| c.state == "running"));
        let id = &first.iter().find(|(n, _)| *n == one).unwrap().1;
        let kept = engine.inspect(id, "ever-prj_1-prod").await.unwrap().ip;

        // Nothing to do again.
        let again = w
            .apply(&state(2, vec![named.clone(), api.clone()]))
            .await
            .unwrap();
        assert!(again.is_empty(), "{again:?}");
        assert!(engine.take_calls().is_empty());

        // An engine that cannot pin the old address: the replica joins at another, and the plan
        // says where.
        engine.refuse_pinned_addresses();
        let mut more = named.clone();
        more.aliases.push("shop.prod.internal".into());
        let moved = w.apply(&state(3, vec![more, api])).await.unwrap();
        assert_eq!(moved.rejoined.len(), 2, "{moved:?}");
        let now = engine.inspect(id, "ever-prj_1-prod").await.unwrap();
        assert_ne!(now.ip, kept);
        let said = moved.rejoined.iter().find(|r| r.container == one).unwrap();
        assert_eq!(said.new_address, now.ip);
        assert_eq!(now.aliases, ["web", host.as_str(), "shop.prod.internal"]);
        assert_eq!(ids(&engine).await, first, "no replica was replaced");
    }

    /// Spec 089 / H68 decision 12: a replica on its app's own network already (it joined before
    /// its more names, or by an older agent) answers there by them once they come, at its address
    /// and with no restart, and only once; on its environment's network nothing changes.
    #[tokio::test]
    async fn a_replica_on_its_apps_network_answers_by_its_more_names_without_a_restart() {
        use crate::engine::Engine as _;

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let app = app_network_name("prj_1", "prod", "shop");
        let mut db = process("res_db", "rel_1", "prod", 1);
        db.process = "db".into();
        db.extra_networks = vec![app.clone()];
        w.apply(&state(1, vec![db.clone()])).await.unwrap();
        let name = db.container_name(0);
        let id = engine
            .containers()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
            .id;
        assert_eq!(engine.inspect(&id, &app).await.unwrap().aliases, ["db"]);
        let _ = engine.take_calls();

        let host = "shop-db.prod.internal".to_owned();
        let mut named = db.clone();
        named.app_aliases = vec![host.clone()];
        let plan = w.apply(&state(2, vec![named.clone()])).await.unwrap();
        assert!(plan.create.is_empty() && plan.remove.is_empty(), "{plan:?}");
        let rejoined: Vec<(&str, &str, Option<&str>)> = plan
            .rejoined
            .iter()
            .map(|r| {
                (
                    r.container.as_str(),
                    r.network.as_str(),
                    r.new_address.as_deref(),
                )
            })
            .collect();
        assert_eq!(rejoined, [(name.as_str(), app.as_str(), None)]);
        let calls = engine.take_calls();
        let changes: Vec<&String> = calls
            .iter()
            .filter(|c| {
                [
                    "create ",
                    "remove ",
                    "stop ",
                    "start ",
                    "connect ",
                    "disconnect ",
                    "rejoin ",
                ]
                .iter()
                .any(|verb| c.starts_with(verb))
            })
            .collect();
        assert_eq!(changes, [&format!("rejoin {name} on {app} as db, {host}")]);
        assert_eq!(
            engine.inspect(&id, &app).await.unwrap().aliases,
            ["db", host.as_str()]
        );
        assert_eq!(
            engine.inspect(&id, &db.network).await.unwrap().aliases,
            ["db"]
        );

        // Nothing to do again.
        let again = w.apply(&state(2, vec![named])).await.unwrap();
        assert!(again.is_empty(), "{again:?}");
        assert!(engine.take_calls().is_empty());
    }

    /// Spec 089 / H68 decision 12: an old replica can end its drain, and go, between the list of
    /// an apply and its turn to join its app's network. That fails no apply; a network the engine
    /// does not have still does.
    #[tokio::test]
    async fn a_replica_gone_since_it_was_listed_has_no_network_to_join() {
        use crate::engine::Engine as _;

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let app = app_network_name("prj_1", "prod", "shop");
        let web = process("res_shop", "rel_1", "prod", 1);
        w.apply(&state(1, vec![web.clone()])).await.unwrap();
        let listed = engine.containers().await.unwrap().remove(0);
        let mut joins = web;
        joins.extra_networks = vec![app];

        let ours = std::collections::BTreeSet::new();
        let missing = w.join_or_gone(&listed, &joins, &ours).await;
        assert!(
            matches!(missing, Err(ApplyError::Engine(EngineError::NotFound(_)))),
            "{missing:?}"
        );
        engine.stop(&listed.id, 0).await.unwrap();
        engine.remove(&listed.id).await.unwrap();
        let gone = w.join_or_gone(&listed, &joins, &ours).await.unwrap();
        assert!(gone.is_none(), "{gone:?}");
    }

    /// Spec 089 / H68 decision 12: a network One no longer needs stays while a container that is
    /// not the state's (a one-off run) is on it, and the periodic correction does not fail on it;
    /// it goes once nothing is on it.
    #[tokio::test]
    async fn the_correction_leaves_a_network_in_use_and_removes_it_after() {
        use crate::engine::Engine as _;

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let app = app_network_name("prj_1", "prod", "shop");
        let mut web = process("res_shop", "rel_1", "prod", 1);
        web.extra_networks = vec![app.clone()];
        let blog = process("res_blog", "rel_1", "prod", 1);
        w.apply(&state(1, vec![web.clone(), blog.clone()]))
            .await
            .unwrap();
        let mut run = engine.spec(&web.container_name(0)).unwrap();
        run.name = "one-off".into();
        run.labels.clear();
        let run = engine.create(&run).await.unwrap();

        let has = || async {
            let networks = engine.networks().await.unwrap();
            networks.iter().any(|n| n.name == app)
        };
        w.apply(&state(2, vec![blog])).await.unwrap();
        assert!(has().await, "the run is still on it");
        w.reconcile().await.unwrap();
        assert!(has().await);
        engine.remove(&run).await.unwrap();
        w.reconcile().await.unwrap();
        assert!(!has().await);
    }

    /// A-H05-7: an older generation is refused and changes nothing; the generation survives a
    /// restart of the agent.
    #[tokio::test]
    async fn a_stale_generation_is_refused() {
        let dir = std::env::temp_dir().join(format!("ever-one-workloads-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), Some(&dir));
        w.apply(&state(5, vec![process("res_a", "rel_1", "prod", 1)]))
            .await
            .unwrap();
        let stale = w.apply(&state(4, vec![])).await.unwrap_err();
        assert_eq!(stale, ApplyError::Stale { got: 4, last: 5 });
        assert_eq!(
            w.observe(None).await.unwrap().containers.len(),
            1,
            "nothing changed"
        );
        // After a restart the generation is remembered.
        let restarted = Workloads::new(engine, Some(&dir));
        assert!(matches!(
            restarted.apply(&state(3, vec![])).await,
            Err(ApplyError::Stale { got: 3, last: 5 })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Decision 5 / A-H05-12: two environments get two networks and each container joins only
    /// its own; an image that cannot be pulled fails the apply with its cause.
    #[tokio::test]
    async fn environments_get_their_own_networks_and_a_pull_failure_says_so() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let (prod, staging) = (
            process("res_a", "rel_1", "prod", 1),
            process("res_b", "rel_1", "staging", 1),
        );
        let plan = w
            .apply(&state(1, vec![prod.clone(), staging.clone()]))
            .await
            .unwrap();
        assert_eq!(
            plan.networks_create,
            ["ever-prj_1-prod", "ever-prj_1-staging"]
        );
        assert_eq!(
            engine.spec(&prod.container_name(0)).unwrap().network,
            "ever-prj_1-prod"
        );
        assert_eq!(
            engine.spec(&staging.container_name(0)).unwrap().network,
            "ever-prj_1-staging"
        );
        let mut broken = process("res_c", "rel_9", "prod", 1);
        broken.image = "ghcr.io/acme/missing@sha256:00".into();
        engine.refuse_pull(&broken.image);
        let failed = w
            .apply(&state(2, vec![prod, staging, broken]))
            .await
            .unwrap_err();
        assert!(
            matches!(
                failed,
                ApplyError::Engine(crate::engine::EngineError::ImagePull(_))
            ),
            "{failed:?}"
        );
    }

    /// Spec 088: an upstream's process names its environment's network and its containers,
    /// which the app gateway's internal network takes.
    #[tokio::test]
    async fn an_upstreams_process_names_its_network_and_its_containers() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let prod = process("res_a", "rel_1", "prod", 2);
        let staging = process("res_b", "rel_1", "staging", 1);
        w.apply(&state(1, vec![prod.clone(), staging.clone()]))
            .await
            .unwrap();
        assert_eq!(w.networks_of(&prod.key()).await, ["ever-prj_1-prod"]);
        assert_eq!(
            w.containers_of(&prod.key(), "ever-prj_1-prod")
                .await
                .unwrap(),
            [prod.container_name(0), prod.container_name(1)]
        );
        // As One's edge states name it: with the environment.
        let scoped = format!("{}/{}", staging.scope(), staging.process);
        assert_eq!(
            w.containers_of(&scoped, "ever-prj_1-staging")
                .await
                .unwrap(),
            [staging.container_name(0)]
        );
        assert_eq!(w.networks_of(&scoped).await, ["ever-prj_1-staging"]);
        // On another network the same process has no containers.
        assert!(
            w.containers_of(&scoped, "ever-prj_1-prod")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(w.networks_of("prod/res_z/web").await.is_empty());
        assert!(
            w.containers_of("prod/res_z/web", "ever-prj_1-prod")
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Spec 088: a key without its environment names the process in
    /// each environment that runs it. Its networks say so, and the containers on one network are
    /// only that environment's: another environment's never join its internal network.
    #[tokio::test]
    async fn a_key_without_its_environment_names_each_environments_process_apart() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        // Another release in staging: a container's name has no environment (decision 5), so the
        // same release of the same resource in two environments of one node takes one name.
        let prod = process("res_a", "rel_1", "prod", 1);
        let staging = process("res_a", "rel_2", "staging", 2);
        w.apply(&state(1, vec![prod.clone(), staging.clone()]))
            .await
            .unwrap();
        let unscoped = prod.key();
        assert_eq!(
            unscoped,
            staging.key(),
            "the same key without the environment"
        );
        assert_eq!(
            w.networks_of(&unscoped).await,
            ["ever-prj_1-prod", "ever-prj_1-staging"]
        );
        assert_eq!(
            w.containers_of(&unscoped, "ever-prj_1-prod").await.unwrap(),
            [prod.container_name(0)]
        );
        assert_eq!(
            w.containers_of(&unscoped, "ever-prj_1-staging")
                .await
                .unwrap(),
            [staging.container_name(0), staging.container_name(1)]
        );
    }

    /// Each managed container the node holds: its name, environment and state.
    async fn seen(w: &Workloads) -> Vec<(String, String, String)> {
        let observed = w.observe(None).await.unwrap();
        observed
            .containers
            .iter()
            .map(|c| (c.name.clone(), c.environment.clone(), c.state.clone()))
            .collect()
    }

    /// Spec 026 / H05 decision 5: two processes never take one container name. A state in which
    /// two do (here the same release of one resource id in two environments), whole, or scoped
    /// against what another scope holds, is refused before anything changes, and the refusal
    /// names the container and both processes.
    #[tokio::test]
    async fn two_processes_that_take_one_name_are_refused_before_anything_changes() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let prod = process("res_a", "rel_1", "prod", 1);
        let staging = process("res_a", "rel_1", "staging", 1);
        let name = prod.container_name(0);
        assert_eq!(staging.container_name(0), name);

        // Whole: nothing of it is created, and the refusal says who takes the name.
        let refused = w
            .apply(&state(1, vec![prod.clone(), staging.clone()]))
            .await
            .unwrap_err();
        let ApplyError::Names(why) = &refused else {
            panic!("{refused:?}");
        };
        for part in [name.as_str(), "prod/res_a/web", "staging/res_a/web"] {
            assert!(why.contains(part), "{why}");
        }
        assert!(seen(&w).await.is_empty());

        // Scoped: prod runs; staging's scoped state would take prod's name.
        w.apply(&scoped(2, &["prod/res_a"], vec![prod]))
            .await
            .unwrap();
        let running = seen(&w).await;
        assert_eq!(running.len(), 1);
        let refused = w
            .apply(&scoped(3, &["staging/res_a"], vec![staging]))
            .await
            .unwrap_err();
        assert!(matches!(refused, ApplyError::Names(_)), "{refused:?}");
        assert_eq!(seen(&w).await, running);

        // A resource id of staging's own takes a name of its own.
        let own = process("res_s", "rel_1", "staging", 1);
        w.apply(&scoped(4, &["staging/res_s"], vec![own]))
            .await
            .unwrap();
        assert_eq!(seen(&w).await.len(), 2);
    }

    /// An agent before this check could keep such a pair: a whole state's first apply failed at
    /// the second container, and the same state sent again found the name held. What it kept stops
    /// no other scope and not the end of one of the two; only a state that takes the name again
    /// is refused.
    #[tokio::test]
    async fn a_pair_kept_from_before_the_check_stops_no_other_scope() {
        let w = Workloads::new(Arc::new(FakeEngine::new()), None);
        let prod = process("res_a", "rel_1", "prod", 1);
        let staging = process("res_a", "rel_1", "staging", 1);
        let other = process("res_b", "rel_1", "prod", 1);
        w.apply(&scoped(1, &["prod/res_a"], vec![prod.clone()]))
            .await
            .unwrap();
        w.kept.lock().await.desired.push(staging);

        w.apply(&scoped(2, &["prod/res_b"], vec![other]))
            .await
            .unwrap();
        let refused = w
            .apply(&scoped(3, &["prod/res_a"], vec![prod.clone()]))
            .await
            .unwrap_err();
        assert!(matches!(refused, ApplyError::Names(_)), "{refused:?}");

        w.apply(&scoped(4, &["staging/res_a"], vec![]))
            .await
            .unwrap();
        w.apply(&scoped(5, &["prod/res_a"], vec![prod]))
            .await
            .unwrap();
        assert_eq!(seen(&w).await.len(), 2);
    }

    fn scoped(generation: u64, scope: &[&str], processes: Vec<ProcessSpec>) -> NodeState {
        NodeState {
            inline_volumes: Vec::new(),
            volumes: Vec::new(),
            scope: Some(scope.iter().map(|s| (*s).to_owned()).collect()),
            ..state(generation, processes)
        }
    }

    /// One workload applied at a time (the `node` adapter's way): another workload on the same
    /// node is never touched, its network stays while it uses it, a new definition is a new
    /// container and a new replica count is not, and generations are judged per workload.
    #[tokio::test]
    async fn a_scoped_apply_touches_only_its_own_workload() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let mut a = process("res_a", "", "prod", 1);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        let mut b = process("res_b", "", "prod", 1);
        b.template = Some("bbbbbbbbbbbbbbbb".into());
        w.apply(&scoped(10, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.apply(&scoped(5, &["prod/res_b"], vec![b.clone()]))
            .await
            .unwrap();
        assert_eq!(w.observe(None).await.unwrap().containers.len(), 2);

        // A process outside the scope is refused.
        let outside = w
            .apply(&scoped(11, &["prod/res_a"], vec![b.clone()]))
            .await
            .unwrap_err();
        assert!(matches!(outside, ApplyError::OutOfScope(_)), "{outside:?}");

        // Scaling a: same names for the replicas that stay; b untouched.
        a.replicas = 2;
        let scaled = w
            .apply(&scoped(12, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        assert_eq!(scaled.create, [a.container_name(1)]);
        assert!(scaled.remove.is_empty());
        assert_eq!(scaled.keep, [a.container_name(0)]);

        // A new definition of a under `recreate`: new containers, the old ones go at once.
        a.template = Some("cccccccccccccccc".into());
        a.rollout = Some(RolloutSpec {
            strategy: Strategy::Recreate,
            ..RolloutSpec::default()
        });
        let replaced = w
            .apply(&scoped(13, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        assert_eq!((replaced.create.len(), replaced.remove.len()), (2, 2));

        // Destroying a (an empty scoped state) keeps b and the network b uses.
        let gone = w.apply(&scoped(14, &["prod/res_a"], vec![])).await.unwrap();
        assert_eq!(gone.remove.len(), 2);
        assert!(gone.networks_remove.is_empty(), "{gone:?}");
        let left = w.observe(None).await.unwrap();
        assert_eq!(left.containers.len(), 1);
        assert_eq!(left.containers[0].key, "res_b/web");
        assert_eq!(left.desired, [b.clone()]);
        let only_b = w.observe(Some(&["prod/res_b".to_owned()])).await.unwrap();
        assert_eq!(only_b.containers.len(), 1);

        // b's generation is its own: 6 is newer for b although a reached 14. b was the
        // network's last user, so it goes with b.
        let b_gone = w.apply(&scoped(6, &["prod/res_b"], vec![])).await.unwrap();
        assert_eq!(b_gone.networks_remove, ["ever-prj_1-prod"]);
        // A whole-node apply must be newer than everything.
        assert!(matches!(
            w.apply(&state(13, vec![])).await,
            Err(ApplyError::Stale { got: 13, last: 14 })
        ));
        assert!(w.apply(&state(15, vec![])).await.unwrap().is_empty());
    }

    /// The names of the engine's containers for `p`'s template, and those of any other.
    async fn split(engine: &FakeEngine, p: &ProcessSpec) -> (Vec<String>, Vec<String>) {
        let all = crate::engine::Engine::containers(engine).await.unwrap();
        let (new, old): (Vec<_>, Vec<_>) = all
            .into_iter()
            .filter(|c| c.labels.get("ever.resource") == Some(&p.resource))
            .partition(|c| p.is_current(c));
        (
            new.into_iter().map(|c| c.name).collect(),
            old.into_iter().map(|c| c.name).collect(),
        )
    }

    /// Waits until the drains spawned by `advance` have ended (no drain wait in tests): no
    /// container the engine still has is draining. A fixed sleep was not enough on a loaded
    /// machine. At most a minute; then the test fails, naming what still drains.
    async fn drained(w: &Workloads, engine: &FakeEngine) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
        loop {
            let draining: Vec<String> = crate::engine::Engine::containers(engine)
                .await
                .unwrap()
                .into_iter()
                .filter(|c| w.health_of(&c.name).draining)
                .map(|c| c.name)
                .collect();
            if draining.is_empty() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "still draining after a minute: {draining:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Decisions 13-14 / A-H05-6: a new definition rolls one replica at a time: a new one
    /// starts, an old one is drained and stops only once a new one is ready, the count never
    /// drops below what was asked, and the rollout ends `done`.
    #[tokio::test]
    async fn a_rolling_replace_keeps_serving_until_the_new_replicas_are_ready() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let mut a = process("res_a", "", "prod", 2);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        // Readiness by probe: the old replicas' results must outlive the new definition.
        a.readiness = Some(ever_one_node_proto::runtime::ProbeSpec {
            kind: ever_one_node_proto::runtime::ProbeKind::Http,
            port: Some(8080),
            path: Some("/ready".into()),
            command: vec![],
            period_s: 10,
            timeout_s: 1,
            failure_threshold: 1,
        });
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.supervise(super::now_ms(), true).await.unwrap();

        a.template = Some("cccccccccccccccc".into());
        let plan = w
            .apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        assert_eq!(plan.create, [a.container_name(0)], "one above the count");
        assert!(plan.remove.is_empty(), "{plan:?}");
        let rollout = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(
            (rollout.key.as_str(), rollout.state.as_str()),
            ("res_a/web", RolloutStatus::PROGRESSING)
        );

        let mut serving_low = w.addresses("res_a/web", 8080).await.len();
        assert_eq!(serving_low, 2, "the old replicas serve");
        for _ in 0..6 {
            w.supervise(super::now_ms(), true).await.unwrap();
            w.advance(super::now_ms()).await.unwrap();
            serving_low = serving_low.min(w.addresses("res_a/web", 8080).await.len());
            drained(&w, &engine).await;
            let (new, old) = split(&engine, &a).await;
            if old.is_empty() && new.len() == 2 {
                break;
            }
        }
        w.advance(super::now_ms()).await.unwrap();
        let (new, old) = split(&engine, &a).await;
        assert_eq!(new.len(), 2, "{new:?}");
        assert!(old.is_empty(), "{old:?}");
        assert!(serving_low >= 2, "never fewer than asked: {serving_low}");
        let done = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(done.state, RolloutStatus::DONE);
    }

    /// A fast rollback (decisions 13-14): the earlier definition is applied again while its
    /// replica is still draining. That replica is not reused; once its drain removes it, a fresh
    /// replica of the same name starts, and it starts with no health of its own yet: never the
    /// drained one's `draining` (it would never serve, and the rollout would time out) nor its
    /// `ready` (it would count before its probe passed). Here the drain ends between the
    /// supervisor's look and the rollout's step, the window that once handed the flag over.
    #[tokio::test(start_paused = true)]
    async fn a_fast_rollback_during_the_drain_serves_a_fresh_replica() {
        let engine = Arc::new(FakeEngine::new());
        let drain = std::time::Duration::from_millis(200);
        let w = Workloads::new(engine.clone(), None).with_drain(drain);
        let mut a = process("res_a", "", "prod", 1);
        a.readiness = Some(ever_one_node_proto::runtime::ProbeSpec {
            kind: ever_one_node_proto::runtime::ProbeKind::Http,
            port: Some(8080),
            path: Some("/ready".into()),
            command: vec![],
            period_s: 10,
            timeout_s: 1,
            failure_threshold: 1,
        });
        let first = Some("aaaaaaaaaaaaaaaa".to_owned());
        a.template.clone_from(&first);
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.supervise(super::now_ms(), true).await.unwrap();
        let earlier = a.container_name(0);

        // The new definition: its replica serves, the earlier one is drained.
        a.template = Some("cccccccccccccccc".into());
        w.apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        for _ in 0..4 {
            w.supervise(super::now_ms(), true).await.unwrap();
            w.advance(super::now_ms()).await.unwrap();
        }
        assert!(w.health_of(&earlier).draining, "the earlier replica drains");

        // The rollback, before that drain ends: the draining replica is the one it names.
        a.template = first;
        w.apply(&scoped(3, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.supervise(super::now_ms(), true).await.unwrap();
        // The drain ends (stop, remove) after the supervisor looked, before the step.
        tokio::time::sleep(drain * 2).await;
        assert!(
            engine.spec(&earlier).is_none(),
            "the drained replica is gone"
        );
        w.advance(super::now_ms()).await.unwrap();
        assert!(
            engine.spec(&earlier).is_some(),
            "a fresh replica takes the name"
        );
        assert!(
            !w.health_of(&earlier).draining && !w.health_of(&earlier).ready,
            "the fresh replica has no health of its own yet"
        );

        let mut serving = Vec::new();
        for _ in 0..16 {
            w.supervise(super::now_ms(), true).await.unwrap();
            w.advance(super::now_ms()).await.unwrap();
            tokio::time::sleep(drain / 4).await;
            serving = w.addresses("res_a/web", 8080).await;
            if serving.len() == 1 && split(&engine, &a).await.1.is_empty() {
                break;
            }
        }
        assert_eq!(
            serving.len(),
            1,
            "the rolled-back definition serves: {serving:?}"
        );
        let (new, old) = split(&engine, &a).await;
        assert_eq!(new, [earlier], "{new:?}");
        assert!(old.is_empty(), "the replaced definition is gone: {old:?}");
        let done = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(done.state, RolloutStatus::DONE, "{done:?}");
    }

    /// Spec 034 / H13: a replica a rollout starts mounts its process's volumes, like the one the
    /// apply started (a rolled replica once started without them, writing to its own layer).
    #[tokio::test]
    async fn a_rolled_replica_mounts_its_process_volumes() {
        use ever_one_node_proto::runtime::VolumeMountSpec;
        use ever_one_node_proto::volume::{NodeDriver, VolumeCreate};
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let data = VolumeCreate {
            id: "res_vol".into(),
            name: "ever-res_vol".into(),
            driver: NodeDriver::Dir,
            pool: None,
            size_mib: 64,
            part: None,
            encrypted: false,
        };
        let mut a = process("res_a", "", "prod", 2);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        a.volumes = vec![VolumeMountSpec {
            name: data.name.clone(),
            path: "/data".into(),
            ..VolumeMountSpec::default()
        }];
        let with = |generation: u64, p: &ProcessSpec| {
            let mut s = scoped(generation, &["prod/res_a"], vec![p.clone()]);
            s.volumes = vec![data.clone()];
            s
        };
        w.apply(&with(1, &a)).await.unwrap();
        a.template = Some("cccccccccccccccc".into());
        w.apply(&with(2, &a)).await.unwrap();
        for _ in 0..6 {
            w.supervise(super::now_ms(), true).await.unwrap();
            w.advance(super::now_ms()).await.unwrap();
            drained(&w, &engine).await;
            let (new, old) = split(&engine, &a).await;
            if old.is_empty() && new.len() == 2 {
                break;
            }
        }
        let (new, _) = split(&engine, &a).await;
        assert_eq!(new.len(), 2, "{new:?}");
        // Replica 1 was started by the rollout, replica 0 by the apply: both mount the volume.
        for name in &new {
            let spec = engine.spec(name).unwrap();
            assert!(
                spec.mounts
                    .iter()
                    .any(|m| m.source == "ever-res_vol" && m.target == "/data"),
                "{name}: {:?}",
                spec.mounts
            );
        }
    }

    /// Decision 13 with `max_surge: 0` and one replica allowed unavailable: an old replica stops
    /// before each new one starts, so the process never runs above its count.
    #[tokio::test]
    async fn a_rollout_without_surge_replaces_in_place() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let mut a = process("res_a", "", "prod", 2);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        a.rollout = Some(RolloutSpec {
            max_surge: 0,
            max_unavailable: 1,
            ..RolloutSpec::default()
        });
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();

        a.template = Some("cccccccccccccccc".into());
        let plan = w
            .apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        assert!(plan.create.is_empty() && plan.remove.is_empty(), "{plan:?}");
        for _ in 0..6 {
            w.advance(super::now_ms()).await.unwrap();
            let live = crate::engine::Engine::containers(engine.as_ref())
                .await
                .unwrap()
                .iter()
                .filter(|c| !w.health_of(&c.name).draining)
                .count();
            assert!(live <= 2, "never above the count: {live}");
            drained(&w, &engine).await;
            let (new, old) = split(&engine, &a).await;
            if old.is_empty() && new.len() == 2 {
                break;
            }
        }
        w.advance(super::now_ms()).await.unwrap();
        let (new, old) = split(&engine, &a).await;
        assert_eq!((new.len(), old.len()), (2, 0));
        let done = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(done.state, RolloutStatus::DONE);
    }

    /// Decision 13 / A-H05-16: a replaced replica leaves the edge, then stops as soon as the edge
    /// reports nothing in flight to it, not after its whole grace.
    #[tokio::test(start_paused = true)]
    async fn a_drain_ends_when_nothing_is_in_flight() {
        use std::sync::atomic::{AtomicU64, Ordering};

        /// The edge's count, set by the test; the addresses it was asked about.
        struct Counter(AtomicU64, std::sync::Mutex<Vec<String>>);

        #[async_trait::async_trait]
        impl super::InFlight for Counter {
            async fn in_flight(&self, ip: &str) -> Option<u64> {
                self.1.lock().unwrap().push(ip.to_owned());
                Some(self.0.load(Ordering::SeqCst))
            }
        }

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let counter = Arc::new(Counter(AtomicU64::new(2), std::sync::Mutex::default()));
        w.set_in_flight(counter.clone());
        let mut a = process("res_a", "", "prod", 1);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        a.stop_grace_s = Some(30);
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let (first, _) = split(&engine, &a).await;

        a.template = Some("cccccccccccccccc".into());
        w.apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.advance(super::now_ms()).await.unwrap();
        assert!(
            w.addresses("res_a/web", 8080).await.len() == 1,
            "only the new replica serves"
        );

        // Two requests still in flight: the old replica keeps running.
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert_eq!(split(&engine, &a).await.1, first, "still draining");
        let asked = counter.1.lock().unwrap().clone();
        assert!(
            !asked.is_empty() && asked.iter().all(|ip| ip.starts_with("10.0.0.")),
            "{asked:?}"
        );

        // None left: it stops at once, well inside its 30 s grace.
        counter.0.store(0, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(split(&engine, &a).await.1.is_empty(), "drained and stopped");
    }

    /// A-H05-4: a new replica in a crash loop fails the rollout without waiting for its timeout;
    /// the old replica keeps serving and the failure says why.
    #[tokio::test]
    async fn a_crash_loop_fails_the_rollout_at_once() {
        use crate::engine::BEHAVIOR_ENV;

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let mut a = process("res_a", "", "prod", 1);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let (first, _) = split(&engine, &a).await;

        a.template = Some("cccccccccccccccc".into());
        a.env.insert(BEHAVIOR_ENV.into(), "crash-loop".into());
        w.apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let started = w.observe(None).await.unwrap().rollouts[0].started_ms;
        for _ in 0..5 {
            w.advance(started + 1_000).await.unwrap();
        }
        let failed = w.observe(None).await.unwrap().rollouts[0].clone();
        assert_eq!(failed.state, RolloutStatus::FAILED);
        assert_eq!(failed.cause.as_deref(), Some(RolloutStatus::CRASH_LOOP));
        let reason = failed.reason.unwrap_or_default();
        assert!(
            reason.contains("crash loop") && reason.contains("last exited with 1"),
            "{reason}"
        );
        let (new, old) = split(&engine, &a).await;
        assert!(new.is_empty(), "{new:?}");
        assert_eq!(old, first, "the earlier definition keeps serving");
    }

    /// Decision 16a / A-H05-16: a new replica the engine refuses to start fails the rollout at
    /// once with the typed cause; the earlier definition keeps serving.
    #[tokio::test]
    async fn a_replica_that_cannot_start_fails_the_rollout_with_its_cause() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let mut a = process("res_a", "", "prod", 2);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();

        // The new definition's first replica starts; the engine refuses the second (its fixed
        // host port is taken).
        a.template = Some("cccccccccccccccc".into());
        a.image = "ghcr.io/acme/web@sha256:next".into();
        w.apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        engine.refuse_start(
            &a.image,
            "Bind for 0.0.0.0:8080 failed: port is already allocated",
        );
        w.advance(super::now_ms()).await.unwrap();
        let failed = w.observe(None).await.unwrap().rollouts[0].clone();
        assert_eq!(failed.state, RolloutStatus::FAILED);
        assert_eq!(failed.cause.as_deref(), Some("PortInUse"));
        let reason = failed.reason.unwrap_or_default();
        assert!(reason.contains("cannot start (PortInUse)"), "{reason}");
        drained(&w, &engine).await;
        let (new, old) = split(&engine, &a).await;
        assert_eq!(new, [a.container_name(0)], "the ready new replica stays");
        assert_eq!(
            old.len(),
            1,
            "the earlier definition keeps serving: {old:?}"
        );

        // The apply's own failure says the cause too.
        let outcome = super::engine_failure(&crate::engine::EngineError::Refused(
            "invalid mount config for type \"bind\": bind source path does not exist".into(),
        ));
        let ever_one_node_proto::command::Outcome::Error {
            failure: Some(f), ..
        } = outcome
        else {
            panic!("{outcome:?}");
        };
        assert_eq!(
            (f.cause.as_deref(), f.resource.as_deref()),
            (Some("Mount"), None)
        );
    }

    /// Decision 16: a rollout whose new replicas are not ready by its timeout fails: they go,
    /// the earlier definition keeps serving, the reconcile does not start them again, and the
    /// failure says why.
    #[tokio::test]
    async fn a_rollout_past_its_timeout_fails_and_the_old_replicas_keep_serving() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_drain(std::time::Duration::ZERO);
        let mut a = process("res_a", "", "prod", 1);
        a.template = Some("aaaaaaaaaaaaaaaa".into());
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let (first, _) = split(&engine, &a).await;

        a.template = Some("cccccccccccccccc".into());
        a.rollout = Some(RolloutSpec {
            timeout_s: 60,
            ..RolloutSpec::default()
        });
        w.apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        // The new replica crashes at once.
        engine.exit(&a.container_name(0), 1);
        let started = w.observe(None).await.unwrap().rollouts[0].started_ms;
        w.advance(started + 1_000).await.unwrap();
        assert_eq!(split(&engine, &a).await.1, first, "still serving");

        w.advance(started + 60_000).await.unwrap();
        let (new, old) = split(&engine, &a).await;
        assert!(new.is_empty(), "{new:?}");
        assert_eq!(old, first);
        let failed = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(failed.state, RolloutStatus::FAILED);
        assert_eq!(failed.cause.as_deref(), Some(RolloutStatus::TIMEOUT));
        assert!(
            failed
                .reason
                .as_deref()
                .unwrap_or_default()
                .starts_with("0 of 1"),
            "{failed:?}"
        );

        // The reconcile holds the earlier definition.
        w.reconcile().await.unwrap();
        let (new, old) = split(&engine, &a).await;
        assert!(new.is_empty(), "{new:?}");
        assert_eq!(old, first);

        // Applied again, it rolls again.
        w.apply(&scoped(3, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        w.advance(super::now_ms()).await.unwrap();
        assert_eq!(split(&engine, &a).await.0, [a.container_name(0)]);
        let again = &w.observe(None).await.unwrap().rollouts[0];
        assert_eq!(again.state, RolloutStatus::PROGRESSING);
    }

    /// Without a template hash the release names the definition: the same release applied again
    /// is no rollout.
    #[tokio::test]
    async fn the_same_release_applied_again_is_no_rollout() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let a = process("res_a", "rel_1", "prod", 2);
        w.apply(&scoped(1, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let again = w
            .apply(&scoped(2, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        assert!(
            again.create.is_empty() && again.remove.is_empty(),
            "{again:?}"
        );
        assert!(w.observe(None).await.unwrap().rollouts.is_empty());
        w.advance(super::now_ms()).await.unwrap();
        let (new, old) = split(&engine, &a).await;
        assert_eq!((new.len(), old.len()), (2, 0));
    }

    /// Decision 19 / A-H05-9: an image the engine does not hold is pulled with the credential One
    /// mints when the node asks for it; without anyone to ask, as public (refused by a private
    /// registry); an image the engine holds is not asked for again.
    #[tokio::test]
    async fn a_private_image_is_pulled_with_a_credential_asked_just_in_time() {
        /// One's answer, and what it was asked.
        struct Grants(std::sync::Mutex<Vec<serde_json::Value>>);

        #[async_trait::async_trait]
        impl crate::link::Asker for Grants {
            async fn ask(
                &self,
                kind: &str,
                payload: serde_json::Value,
            ) -> Result<serde_json::Value, crate::link::AskError> {
                assert_eq!(kind, ever_one_node_proto::runtime::REGISTRY_PULL);
                self.0.lock().unwrap().push(payload);
                Ok(serde_json::json!({
                    "registry": "ghcr.io", "username": "robot", "secret": "s3cret",
                    "expires_at_ms": 1,
                }))
            }
        }

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let a = process("res_a", "rel_1", "prod", 1);
        engine.require_auth(&a.image, "robot");
        let refused = w.apply(&state(1, vec![a.clone()])).await.unwrap_err();
        assert!(
            matches!(
                refused,
                ApplyError::Engine(crate::engine::EngineError::ImagePull(_))
            ),
            "{refused:?}"
        );

        let grants = Arc::new(Grants(std::sync::Mutex::default()));
        w.set_asker(grants.clone());
        w.apply(&state(2, vec![a.clone()])).await.unwrap();
        let pulled = format!("pull {} as robot", a.image);
        assert!(engine.take_calls().contains(&pulled));
        assert_eq!(
            grants.0.lock().unwrap().as_slice(),
            [serde_json::json!({ "workspace": "ws_1", "resource": "res_a", "image": a.image })]
        );

        // The image is held now: a second replica asks nothing.
        let mut two = a.clone();
        two.replicas = 2;
        w.apply(&state(3, vec![two])).await.unwrap();
        assert_eq!(grants.0.lock().unwrap().len(), 1);
    }

    /// Decision 17: a process waits for the processes it depends on: `started` once one of theirs
    /// runs, `healthy` once one is ready; the supervisor tick starts it then, and the reconcile
    /// does not start it before.
    #[tokio::test]
    async fn a_process_starts_after_the_processes_it_depends_on() {
        use ever_one_node_proto::runtime::{ProbeKind, ProbeSpec, StartAfter};

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let mut db = process("res_a", "rel_1", "prod", 1);
        db.process = "db".into();
        db.readiness = Some(ProbeSpec {
            kind: ProbeKind::Http,
            port: Some(5432),
            path: Some("/ready".into()),
            command: vec![],
            period_s: 10,
            timeout_s: 1,
            failure_threshold: 1,
        });
        let mut web = process("res_a", "rel_1", "prod", 1);
        web.depends_on = vec![StartAfter {
            process: "db".into(),
            healthy: true,
        }];
        let mut worker = process("res_a", "rel_1", "prod", 1);
        worker.process = "worker".into();
        worker.depends_on = vec![StartAfter {
            process: "db".into(),
            healthy: false,
        }];
        let names = || async {
            crate::engine::Engine::containers(engine.as_ref())
                .await
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        };

        let plan = w
            .apply(&state(1, vec![db.clone(), web.clone(), worker.clone()]))
            .await
            .unwrap();
        assert_eq!(
            plan.create,
            [db.container_name(0)],
            "only what waits for nothing"
        );
        // db runs but is not ready yet: the worker (started) goes, web (healthy) waits.
        w.advance(super::now_ms()).await.unwrap();
        let now = names().await;
        assert!(now.contains(&worker.container_name(0)), "{now:?}");
        assert!(!now.contains(&web.container_name(0)), "{now:?}");
        w.reconcile().await.unwrap();
        assert!(
            !names().await.contains(&web.container_name(0)),
            "the reconcile waits too"
        );
        // db turns ready: web starts on the next tick.
        w.supervise(super::now_ms(), true).await.unwrap();
        w.advance(super::now_ms()).await.unwrap();
        assert!(names().await.contains(&web.container_name(0)));
    }

    /// A-H05-17: the node's images, the ones its processes use and keep, and the person's own, each
    /// with what uses it.
    #[tokio::test]
    async fn the_inventory_lists_every_image_with_what_uses_and_keeps_it() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        engine.add_image("user/own:latest");
        engine.add_image("user/unused:latest");
        engine.add_foreign("my-db", &[]);
        let a = process("res_a", "rel_1", "prod", 1);
        w.apply(&state(1, vec![a.clone()])).await.unwrap();
        let images = w.images().await.unwrap();
        let find = |r: &str| {
            images
                .iter()
                .find(|i| i.references.iter().any(|x| x == r))
                .unwrap()
        };
        let ours = find(&a.image);
        assert!(ours.kept && ours.managed, "{ours:?}");
        assert_eq!(ours.used_by, [a.container_name(0)]);
        let own = find("user/own:latest");
        assert!(!own.kept && !own.managed, "{own:?}");
        assert_eq!(own.used_by, ["my-db"]);
        let unused = find("user/unused:latest");
        assert!(unused.used_by.is_empty() && !unused.managed);
    }

    /// H04 / A-H04-7: while nobody asks, the reconcile brings back a removed container, starts a
    /// killed one, removes a managed one nobody asked for, and keeps what it did as drift (across a
    /// restart of the agent); nothing happens before the first apply.
    #[tokio::test]
    async fn the_reconcile_holds_the_last_state_and_keeps_the_drift() {
        use crate::engine::Engine as _;

        let dir = std::env::temp_dir().join(format!("ever-one-drift-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), Some(&dir));
        engine.add_foreign(
            "ever-stray",
            &[
                ("ever.managed", "true"),
                ("ever.resource", "res_x"),
                ("ever.environment", "prod"),
            ],
        );
        assert!(
            w.reconcile().await.unwrap().is_empty(),
            "nothing happens before the first apply"
        );
        let a = process("res_a", "rel_1", "prod", 2);
        w.apply(&scoped(7, &["prod/res_a"], vec![a.clone()]))
            .await
            .unwrap();
        let first = engine
            .containers()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.name == a.container_name(0))
            .unwrap();
        engine.remove(&first.id).await.unwrap();
        engine.exit(&a.container_name(1), 137);

        let drift = w.reconcile().await.unwrap();
        let mut seen: Vec<(String, String)> = drift
            .iter()
            .map(|d| (d.action.clone(), d.container.clone()))
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                ("recreated".to_owned(), a.container_name(0)),
                ("removed".to_owned(), "ever-stray".to_owned()),
                ("restarted".to_owned(), a.container_name(1)),
            ]
        );
        let now = w.observe(None).await.unwrap();
        assert_eq!(now.containers.len(), 2);
        assert!(now.containers.iter().all(|c| c.state == "running"));
        assert_eq!(now.drift.len(), 3);
        let mine = w.observe(Some(&["prod/res_a".to_owned()])).await.unwrap();
        assert_eq!(mine.drift.len(), 2, "the stray's drift is another scope's");
        assert!(
            w.reconcile().await.unwrap().is_empty(),
            "nothing left to do"
        );

        // Kept with the desired state: an agent started again still says so.
        let again = Workloads::new(engine, Some(&dir));
        assert_eq!(again.observe(None).await.unwrap().drift.len(), 3);
        assert!(dir.join("desired.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A replica with a readiness probe serves once it passes and stops after `failure_threshold`
    /// failures in a row, probes wait for their period, a failing liveness probe restarts the
    /// replica, a crash loop counts its restarts, an OOM kill says so.
    #[tokio::test]
    async fn the_supervisor_runs_probes_and_counts_restarts() {
        use ever_one_node_proto::runtime::{ProbeKind, ProbeSpec};

        use crate::engine::BEHAVIOR_ENV;

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let probe = ProbeSpec {
            kind: ProbeKind::Http,
            port: Some(8080),
            path: Some("/ready".into()),
            command: vec![],
            period_s: 10,
            timeout_s: 1,
            failure_threshold: 2,
        };
        let with = |resource: &str, behavior: &str| {
            let mut p = process(resource, "rel_1", "prod", 1);
            p.env.insert(BEHAVIOR_ENV.into(), behavior.into());
            p
        };
        let mut web = with("res_a", "healthy");
        web.readiness = Some(probe.clone());
        let mut sick = with("res_b", "probe-fails");
        sick.readiness = Some(probe.clone());
        let mut dead = with("res_c", "probe-fails");
        dead.liveness = Some(probe.clone());
        let looping = with("res_d", "crash-loop");
        w.apply(&state(
            1,
            vec![web.clone(), sick.clone(), dead.clone(), looping.clone()],
        ))
        .await
        .unwrap();
        let find = |o: &ever_one_node_proto::runtime::NodeObserved, p: &ProcessSpec| {
            o.containers
                .iter()
                .find(|c| c.name == p.container_name(0))
                .cloned()
                .unwrap()
        };

        let before = w.observe(None).await.unwrap();
        assert_eq!(
            find(&before, &web).ready,
            Some(false),
            "not ready before a probe"
        );
        assert_eq!(
            find(&before, &looping).ready,
            None,
            "no probe, no readiness"
        );

        w.supervise(1_000, false).await.unwrap();
        let now = w.observe(None).await.unwrap();
        assert_eq!(find(&now, &web).ready, Some(true));
        assert_eq!(find(&now, &sick).ready, Some(false));
        assert_eq!(
            find(&now, &dead).restarts,
            0,
            "one liveness failure is not enough"
        );

        // Within the period nothing is probed again; after it, the second failure restarts.
        w.supervise(5_000, false).await.unwrap();
        assert_eq!(find(&w.observe(None).await.unwrap(), &dead).restarts, 0);
        w.supervise(12_000, false).await.unwrap();
        let later = w.observe(None).await.unwrap();
        assert_eq!(find(&later, &dead).restarts, 1);
        let crash = find(&later, &looping);
        assert_eq!(crash.state, "restarting");
        assert!(
            crash.restarts >= 1 && crash.exit_code == Some(1),
            "{crash:?}"
        );

        engine.oom_kill(&web.container_name(0));
        let killed = find(&w.observe(None).await.unwrap(), &web);
        assert!(killed.oom_killed && killed.exit_code == Some(137));
        assert_eq!(killed.ready, Some(false));
    }

    /// Decision 12: a workload's lines in one order, with cursors that resume without a repeat
    /// or a gap, a tail, a limit and a process filter; nothing of another workload.
    #[tokio::test]
    async fn logs_are_read_in_order_and_resume_after_a_cursor() {
        use ever_one_node_proto::runtime::{LogCursor, LogRange};

        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let web = process("res_a", "rel_1", "prod", 2);
        let other = process("res_b", "rel_1", "prod", 1);
        w.apply(&state(1, vec![web.clone(), other.clone()]))
            .await
            .unwrap();
        engine.write_log(&web.container_name(0), "GET /", false);
        engine.write_log(&web.container_name(1), "oops", true);
        engine.write_log(&other.container_name(0), "not mine", false);
        let range = |after: Option<String>, tail: Option<u32>, limit: u32| LogRange {
            scope: web.scope(),
            process: Some("web".into()),
            replica: None,
            after,
            tail,
            limit,
        };

        let all = w.logs(&range(None, None, 100)).await.unwrap();
        assert_eq!(
            all.len(),
            6,
            "two start lines per replica, and one each: {all:?}"
        );
        assert!(all.iter().all(|l| l.text != "not mine"));
        let cursors: Vec<LogCursor> = all
            .iter()
            .map(|l| LogCursor::parse(&l.cursor).unwrap())
            .collect();
        assert!(cursors.windows(2).all(|p| p[0] < p[1]), "one order");
        assert!(all.iter().any(|l| l.stderr && l.text == "oops"));

        let first = w.logs(&range(None, None, 1)).await.unwrap();
        assert_eq!(first, all[..1]);
        let rest = w
            .logs(&range(Some(first[0].cursor.clone()), None, 100))
            .await
            .unwrap();
        assert_eq!(rest, all[1..]);
        let tail = w.logs(&range(None, Some(2), 100)).await.unwrap();
        assert_eq!(tail, all[4..]);
        let one = w
            .logs(&LogRange {
                replica: Some(1),
                ..range(None, None, 100)
            })
            .await
            .unwrap();
        assert!(one.iter().all(|l| l.replica == 1) && one.len() == 3);
    }

    #[test]
    fn engine_timestamps_are_read_to_the_nanosecond() {
        use crate::engine::parse_timestamp;

        assert_eq!(parse_timestamp("1970-01-01T00:00:01Z"), Some(1_000_000_000));
        assert_eq!(
            parse_timestamp("2026-11-14T09:44:07.248967123Z"),
            Some(1_794_649_447_248_967_123)
        );
        assert_eq!(
            parse_timestamp("2026-11-14T09:44:07.5Z"),
            Some(1_794_649_447_500_000_000)
        );
        assert_eq!(parse_timestamp("yesterday"), None);
    }

    /// Decision 12a: a workload is pushed when what runs for it changes, not when nothing did;
    /// a snapshot pushes every workload; a workload that no longer runs is pushed once, empty.
    #[tokio::test]
    async fn changes_are_pushed_once_and_snapshots_always() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let a = process("res_a", "rel_1", "prod", 1);
        let b = process("res_b", "rel_1", "prod", 1);
        w.apply(&state(1, vec![a.clone(), b.clone()]))
            .await
            .unwrap();

        let first = w.changes(false).await.unwrap();
        assert_eq!(first.len(), 2, "both are new");
        assert!(
            w.changes(false).await.unwrap().is_empty(),
            "nothing changed"
        );
        assert_eq!(w.changes(true).await.unwrap().len(), 2, "a snapshot");

        engine.exit(&a.container_name(0), 1);
        let changed = w.changes(false).await.unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].scope, a.scope());
        assert_eq!(changed[0].observed.containers[0].state, "exited");

        w.apply(&state(2, vec![b.clone()])).await.unwrap();
        let gone = w.changes(false).await.unwrap();
        assert_eq!(gone.len(), 1);
        assert!(gone[0].observed.containers.is_empty() && gone[0].observed.desired.is_empty());
        assert!(
            w.changes(false).await.unwrap().is_empty(),
            "pushed once, then forgotten"
        );
        let hashes: Vec<String> = w
            .changes(true)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.hash)
            .collect();
        assert_eq!(hashes.len(), 1);
    }

    /// Decision 20 / A-H05-10: a prune removes what nothing needs, oldest first, and keeps what
    /// a keep set names (a rollback's image), what a process runs, and what any container uses.
    #[tokio::test]
    async fn a_prune_keeps_the_keep_set_and_what_runs() {
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        engine.add_image("ghcr.io/acme/web@sha256:rollback");
        engine.add_image("user/own:latest");
        engine.add_image("user/unused:latest");
        engine.add_foreign("my-db", &[]);
        // An older release ran here first.
        let mut earlier = state(1, vec![process("res_a", "old", "prod", 1)]);
        earlier.scope = Some(vec!["prod/res_a".into()]);
        w.apply(&earlier).await.unwrap();
        // Replaced at once (a rolling replace would keep the old replica, and its image, until
        // the new one is ready).
        let mut current = process("res_a", "rel_1", "prod", 1);
        current.rollout = Some(RolloutSpec {
            strategy: Strategy::Recreate,
            ..RolloutSpec::default()
        });
        let mut state = state(2, vec![current]);
        state.scope = Some(vec!["prod/res_a".into()]);
        state.keep_images = vec!["ghcr.io/acme/web@sha256:rollback".into()];
        w.apply(&state).await.unwrap();

        let removed = w.prune().await.unwrap();
        assert_eq!(removed, ["ghcr.io/acme/web@sha256:old"]);
        let left = engine.image_refs();
        assert!(left.contains(&"ghcr.io/acme/web@sha256:rollback".to_owned()));
        assert!(
            left.contains(&"ghcr.io/acme/web@sha256:rel_1".to_owned()),
            "it runs"
        );
        assert!(
            left.contains(&"user/own:latest".to_owned()),
            "a container of the person's uses it"
        );
        assert!(
            left.contains(&"user/unused:latest".to_owned()),
            "the person's own image, which no apply named"
        );
        assert!(w.prune().await.unwrap().is_empty());

        // The workload goes: its keep set goes with it.
        w.apply(&NodeState {
            inline_volumes: Vec::new(),
            generation: 3,
            processes: vec![],
            keep_images: vec![],
            ..state.clone()
        })
        .await
        .unwrap();
        let removed = w.prune().await.unwrap();
        assert_eq!(
            removed,
            [
                "ghcr.io/acme/web@sha256:rollback",
                "ghcr.io/acme/web@sha256:rel_1"
            ]
        );
    }

    /// Decision 19: a pre-pull answers at once, pulls in the background (by digest only, once) what
    /// the node does not hold, and the prune keeps what it pulled until it expires. Spec 034 / H13:
    /// a state's volumes are created before the processes that mount them, mounted by name,
    /// reported by `observe`, and never removed by a later state.
    #[tokio::test]
    async fn volumes_are_created_mounted_and_never_removed_by_an_apply() {
        use ever_one_node_proto::runtime::VolumeMountSpec;
        use ever_one_node_proto::volume::{VolumeCreate, VolumePart};

        use crate::engine::Engine as _;
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None);
        let data = VolumeCreate {
            id: "res_vol".into(),
            name: "ever-res_vol".into(),
            driver: ever_one_node_proto::volume::NodeDriver::Dir,
            pool: None,
            size_mib: 1024,
            part: Some(VolumePart {
                name: "data".into(),
                hash: "sha256:1".into(),
            }),
            encrypted: false,
        };
        let mut web = process("res_a", "rel_1", "prod", 1);
        web.volumes = vec![VolumeMountSpec {
            name: data.name.clone(),
            path: "/data".into(),
            ..VolumeMountSpec::default()
        }];
        let mut with = state(1, vec![web.clone()]);
        with.volumes = vec![data.clone()];
        w.apply(&with).await.unwrap();
        let held = engine.volumes().await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].labels["ever.volume"], "res_vol");
        let spec = engine.spec(&web.container_name(0)).unwrap();
        assert!(
            spec.mounts
                .iter()
                .any(|m| m.source == "ever-res_vol" && m.target == "/data"),
            "{:?}",
            spec.mounts
        );
        assert_eq!(
            w.observe(None).await.unwrap().volumes,
            std::slice::from_ref(&data)
        );

        // A state without the volume (the workload went) leaves it as it is.
        w.apply(&state(2, vec![])).await.unwrap();
        assert_eq!(
            engine.volumes().await.unwrap().len(),
            1,
            "never deleted by an apply"
        );
        assert!(
            w.observe(None).await.unwrap().volumes.is_empty(),
            "no longer asked for"
        );

        // A process may not mount a volume the state does not hold (the engine would make it).
        let mut stray = process("res_b", "rel_1", "prod", 1);
        stray.volumes = vec![VolumeMountSpec {
            name: "ever-res_other".into(),
            path: "/x".into(),
            read_only: true,
            ..VolumeMountSpec::default()
        }];
        let refused = w.apply(&state(3, vec![stray])).await.unwrap_err();
        assert!(matches!(refused, ApplyError::Volume(_)), "{refused:?}");
        assert_eq!(engine.volumes().await.unwrap().len(), 1, "nothing was made");
    }

    /// Spec 034 / H13 decisions 12 and 13 on the node: a bind volume mounts its host path as the
    /// node resolved it, a denied one refuses the apply before anything is made, and a container
    /// with scratch disk is removed with it while one without keeps its anonymous volumes.
    #[tokio::test]
    async fn bind_volumes_mount_checked_host_paths_and_scratch_goes_with_its_container() {
        use ever_one_node_proto::runtime::{RuntimeSpec, Scratch, VolumeMountSpec};

        use crate::engine::{Engine as _, LABEL_SCRATCH};
        let root = std::env::temp_dir().join(format!("ever-one-binds-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("srv/app/data")).unwrap();
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), None).with_host(crate::bind::HostPaths {
            root,
            deny: Vec::new(),
        });
        let bind = |host_path: &str| VolumeMountSpec {
            name: "host".into(),
            path: "/data".into(),
            read_only: true,
            host_path: Some(host_path.into()),
            sub_path: Some("data".into()),
            io: None,
        };
        let mut web = process("res_a", "rel_1", "prod", 1);
        web.volumes = vec![bind("/srv/./app")];
        web.runtime = Some(RuntimeSpec {
            scratch: vec![Scratch {
                path: "/cache".into(),
                size_mib: 100,
            }],
            ..RuntimeSpec::default()
        });
        w.apply(&state(1, vec![web.clone()])).await.unwrap();
        let spec = engine.spec(&web.container_name(0)).unwrap();
        assert!(
            spec.mounts
                .iter()
                .any(|m| m.source == "/srv/app/data" && m.target == "/data" && m.read_only),
            "{:?}",
            spec.mounts
        );
        assert_eq!(spec.labels[LABEL_SCRATCH], "true");
        assert!(
            engine.volumes().await.unwrap().is_empty(),
            "no engine volume"
        );

        // A denied host path refuses the apply, and nothing of it is made.
        let mut bad = process("res_b", "rel_1", "prod", 1);
        bad.volumes = vec![VolumeMountSpec {
            sub_path: None,
            ..bind("/etc")
        }];
        let _ = engine.take_calls();
        let refused = w
            .apply(&state(2, vec![web.clone(), bad]))
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, ApplyError::Volume(why) if why.contains("`/etc`")),
            "{refused:?}"
        );
        assert!(
            !engine.take_calls().iter().any(|c| c.starts_with("create")),
            "nothing created"
        );

        // The workload goes: its container is removed with its scratch disk. A container
        // without scratch is removed as before (control).
        let plain = process("res_c", "rel_1", "prod", 1);
        w.apply(&state(3, vec![plain.clone()])).await.unwrap();
        let calls = engine.take_calls();
        assert!(
            calls.contains(&format!("remove-with-scratch {}", web.container_name(0))),
            "{calls:?}"
        );
        w.apply(&state(4, vec![])).await.unwrap();
        let calls = engine.take_calls();
        assert!(
            calls.contains(&format!("remove {}", plain.container_name(0))),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn a_pre_pull_pulls_ahead_once_and_the_prune_keeps_it_a_while() {
        use ever_one_node_proto::runtime::{PULLED_AHEAD_FOR_MS, Prepull};

        let engine = Arc::new(FakeEngine::new());
        let w = Arc::new(Workloads::new(engine.clone(), None));
        let held = format!("ghcr.io/acme/web@sha256:{}", "a".repeat(64));
        let next = format!("ghcr.io/acme/web@sha256:{}", "b".repeat(64));
        engine.add_image(&held);
        let ask = Prepull {
            workspace: "ws_1".into(),
            resource: "res_a".into(),
            images: vec![
                next.clone(),
                held.clone(),
                "ghcr.io/acme/web:1.4".into(),
                next.clone(),
            ],
        };
        let answer = w.prepull(ask.clone()).await;
        assert_eq!(answer.pulling, std::slice::from_ref(&next));
        assert_eq!(answer.held, std::slice::from_ref(&held));
        assert_eq!(answer.refused, ["ghcr.io/acme/web:1.4"]);
        // A second ask while the first pulls (or after) starts no second pull.
        let again = w.prepull(ask).await;
        assert!(again.refused.len() == 1 && again.pulling.len() + again.held.len() == 2);

        // The pull goes on after the answer; the image is then kept ahead.
        let mut until = None;
        for _ in 0..6_000 {
            until = w.kept.lock().await.ahead.get(&next).copied();
            if until.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let until = until.expect("the image was pulled ahead");
        assert!(until > super::now_ms() + PULLED_AHEAD_FOR_MS - 60_000);
        let pulls: Vec<String> = engine
            .take_calls()
            .into_iter()
            .filter(|c| c.starts_with("pull "))
            .collect();
        assert_eq!(pulls, [format!("pull {next}")]);
        let listed = w.images().await.unwrap();
        let ahead = listed
            .iter()
            .find(|i| i.references.contains(&next))
            .unwrap();
        assert!(ahead.kept && ahead.managed, "{ahead:?}");

        // No apply names it, yet the prune leaves it until it expires; then it is One's to remove.
        assert!(w.prune().await.unwrap().is_empty());
        w.kept.lock().await.ahead.insert(next.clone(), 1);
        assert_eq!(w.prune().await.unwrap(), std::slice::from_ref(&next));
        assert!(w.kept.lock().await.ahead.is_empty());
        assert!(
            engine.image_refs().contains(&held),
            "an image no apply or pre-pull named stays"
        );
    }

    /// One as a node's secret asks meet it: a value for every secret but `REFUSED`, every
    /// `secret.value` asked recorded; an image pull gets no credential (a public pull).
    struct SecretOne(std::sync::Mutex<Vec<serde_json::Value>>);

    #[async_trait::async_trait]
    impl crate::link::Asker for SecretOne {
        async fn ask(
            &self,
            kind: &str,
            payload: serde_json::Value,
        ) -> Result<serde_json::Value, crate::link::AskError> {
            if kind == ever_one_node_proto::runtime::REGISTRY_PULL {
                return Ok(serde_json::Value::Null);
            }
            assert_eq!(kind, ever_one_node_proto::runtime::SECRET_VALUE);
            self.0.lock().unwrap().push(payload.clone());
            let name = payload["secret"].as_str().unwrap_or_default().to_owned();
            if name == "REFUSED" {
                return Err(crate::link::AskError::Refused {
                    code: "forbidden".into(),
                    message: "`res_a` does not run on this server".into(),
                });
            }
            Ok(serde_json::json!({ "value": format!("planted-{}", name.len()) }))
        }
    }

    /// Spec 025 decision 12 (A-H04-9 on the fake engine): a secret variable and a secret file are
    /// asked of One just in time, given to the container (the file from a tmpfs, read-only), held
    /// in memory for the next replica, and never written to the node's state; a secret One refuses
    /// starts nothing.
    #[tokio::test]
    async fn secrets_are_fetched_just_in_time_and_never_kept() {
        use ever_one_node_proto::runtime::{FileSpec, SecretEnv, SecretOnNode};

        let scratch = std::env::temp_dir().join(format!("one-secrets-{}", ulid::Ulid::new()));
        let state_dir = scratch.join("state");
        let files = scratch.join("run");
        let table = format!("tmpfs {} tmpfs rw,nosuid 0 0\n", files.display());
        let engine = Arc::new(FakeEngine::new());
        let w =
            Workloads::new(engine.clone(), Some(&state_dir)).with_files_dir(&files, Some(table));
        let one = Arc::new(SecretOne(std::sync::Mutex::new(Vec::new())));
        w.set_asker(one.clone());
        let reference = |secret: &str| SecretOnNode {
            secret: secret.into(),
            release: "rel_1".into(),
        };
        let mut a = process("res_a", "rel_1", "prod", 1);
        a.secret_env = vec![SecretEnv {
            name: "DATABASE_URL".into(),
            value_from: reference("DATABASE_URL"),
        }];
        a.files = vec![
            FileSpec {
                path: "/etc/app/key.pem".into(),
                mode: 0o400,
                uid: None,
                gid: None,
                content: None,
                secret: Some(reference("/etc/app/key.pem")),
                certificate: None,
            },
            FileSpec {
                path: "/etc/app/app.toml".into(),
                mode: 0o444,
                uid: None,
                gid: None,
                content: Some("port = 8080".into()),
                secret: None,
                certificate: None,
            },
        ];
        w.apply(&state(1, vec![a.clone()])).await.unwrap();
        // "DATABASE_URL" is 12 characters, "/etc/app/key.pem" 16.
        let (env_value, file_value) = ("planted-12", "planted-16");
        let spec = engine.spec(&a.container_name(0)).unwrap();
        assert_eq!(spec.env["DATABASE_URL"], env_value);
        assert_eq!(spec.mounts.len(), 2);
        let key = &spec.mounts[0];
        assert_eq!(
            (key.target.as_str(), key.read_only),
            ("/etc/app/key.pem", true)
        );
        assert!(key.source.starts_with(&*files.to_string_lossy()), "{key:?}");
        assert_eq!(std::fs::read_to_string(&key.source).unwrap(), file_value);
        assert_eq!(
            std::fs::read_to_string(&spec.mounts[1].source).unwrap(),
            "port = 8080"
        );
        let asked = one.0.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert_eq!(
            (&asked[0]["ref"], &asked[0]["kind"], &asked[0]["process"]),
            (
                &serde_json::json!("rel_1"),
                &serde_json::json!("env"),
                &serde_json::json!("web")
            )
        );

        // The node's state holds the references, never a value; the tmpfs holds the file (the
        // scan's control).
        let needles: [&[u8]; 2] = [env_value.as_bytes(), file_value.as_bytes()];
        assert!(crate::desired::scan(&state_dir, &needles, &[]).is_empty());
        assert!(
            std::fs::read_to_string(state_dir.join("desired.json"))
                .unwrap()
                .contains("\"ref\":\"rel_1\"")
        );
        assert_eq!(crate::desired::scan(&files, &needles, &[]).len(), 1);

        // A second replica asks nothing again: the values are held in memory.
        let mut two = a.clone();
        two.replicas = 2;
        w.apply(&state(2, vec![two])).await.unwrap();
        assert_eq!(one.0.lock().unwrap().len(), 2);

        // One refuses: the process does not start, and says why.
        let mut b = process("res_b", "rel_9", "prod", 1);
        b.secret_env = vec![SecretEnv {
            name: "TOKEN".into(),
            value_from: SecretOnNode {
                secret: "REFUSED".into(),
                release: "rel_9".into(),
            },
        }];
        let refused = w.apply(&state(3, vec![b.clone()])).await.unwrap_err();
        assert!(
            matches!(&refused, ApplyError::Secret(why) if why.contains("does not run on this server")),
            "{refused:?}"
        );
        assert!(engine.spec(&b.container_name(0)).is_none());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// An agent inside another process writes its processes' files under a scratch directory of
    /// its own, gone with the runtime; a directory it was given stays.
    #[test]
    fn a_scratch_files_directory_goes_with_its_runtime() {
        let w = Workloads::new(Arc::new(FakeEngine::new()), None).with_scratch_files();
        let dir = w.files_dir.clone();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        assert!(
            w.mounts
                .as_deref()
                .is_some_and(|m| m.contains(&dir.display().to_string())),
            "the scratch directory stands in for the tmpfs"
        );
        std::fs::create_dir_all(dir.join("ever-res-web-0-1")).unwrap();
        std::fs::write(dir.join("ever-res-web-0-1").join("file-0"), "secret").unwrap();
        drop(w);
        assert!(!dir.exists(), "{} is left", dir.display());

        let given = std::env::temp_dir().join(format!("one-given-files-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&given).unwrap();
        drop(Workloads::new(Arc::new(FakeEngine::new()), None).with_files_dir(&given, None));
        assert!(
            given.exists(),
            "a given directory is not the runtime's to remove"
        );
        let _ = std::fs::remove_dir_all(&given);
    }

    /// One's certificates for `certificate.value`: `db.example.com` is held (`CHAIN-0`,
    /// `KEY-0`), any other host is refused as One refuses one it holds none for.
    struct CertificateOne(std::sync::Mutex<Vec<serde_json::Value>>);

    #[async_trait::async_trait]
    impl crate::link::Asker for CertificateOne {
        async fn ask(
            &self,
            kind: &str,
            payload: serde_json::Value,
        ) -> Result<serde_json::Value, crate::link::AskError> {
            if kind == ever_one_node_proto::runtime::REGISTRY_PULL {
                return Ok(serde_json::Value::Null);
            }
            assert_eq!(kind, ever_one_node_proto::runtime::CERTIFICATE_VALUE);
            self.0.lock().unwrap().push(payload.clone());
            if payload["host"] != "db.example.com" {
                return Err(crate::link::AskError::Refused {
                    code: "not_found".into(),
                    message: format!(
                        "no-certificate: {}: One holds no certificate for it",
                        payload["host"].as_str().unwrap_or_default()
                    ),
                });
            }
            Ok(serde_json::json!({ "chain_pem": "CHAIN-0", "key_pem": "KEY-0" }))
        }
    }

    /// A file its owner may not write, as a renewal finds a certificate's chain: on unix its mode
    /// set here, so the umask does not matter.
    fn a_file_its_owner_may_not_write(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let scratch = std::env::temp_dir().join(format!("one-{tag}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&scratch).unwrap();
        let path = scratch.join("file-0");
        std::fs::write(&path, "CHAIN-0").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // The group may write, the owner may not: not `readonly()`, and clearing the write
            // bits (0o444) is not this mode either.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o464)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let mut read_only = std::fs::metadata(&path).unwrap().permissions();
            read_only.set_readonly(true);
            std::fs::set_permissions(&path, read_only).unwrap();
        }
        (scratch, path)
    }

    /// A renewal rewrites a file its owner may not write (a certificate's chain) in place, as an
    /// agent that owns the file but is not root must. Opening it makes it writable by its owner
    /// and changes nothing else; that is checked, so the test holds as root too, whose writes a
    /// mode does not stop. The write puts the new content in the same file, and its exact
    /// permissions come back.
    #[test]
    fn a_file_its_owner_may_not_write_is_rewritten_in_place_with_its_permissions_back() {
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let (scratch, path) = a_file_its_owner_may_not_write("rewrite");
        let before = std::fs::metadata(&path).unwrap();

        let rewrite = super::Rewrite::open(&path).unwrap();
        let open = std::fs::metadata(&path).unwrap().permissions();
        #[cfg(unix)]
        assert_eq!(
            open.mode() & 0o7777,
            0o664,
            "writable by its owner while open, nothing else"
        );
        #[cfg(not(unix))]
        assert!(!open.readonly(), "writable while open");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "CHAIN-0",
            "opening changes no content"
        );
        rewrite.write(b"CHAIN-2").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "CHAIN-2");
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            after.permissions(),
            before.permissions(),
            "its exact permissions"
        );
        #[cfg(unix)]
        {
            assert_eq!(after.ino(), before.ino(), "the same file");
            assert_eq!(after.permissions().mode() & 0o7777, 0o464);
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A rewrite whose content is written but whose permissions cannot be given back (its file was
    /// removed while it was open) counts as written, so the pair's reload follows. Counted as not
    /// written, the reload would be held, and the next delivery would find both parts current and
    /// never send it. The permissions not given back are logged.
    #[test]
    fn a_rewrite_whose_permissions_are_not_given_back_counts_as_written_and_says_so() {
        let (scratch, path) = a_file_its_owner_may_not_write("restore");
        let rewrite = super::Rewrite::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let warnings = Warnings::capture();

        let written = rewrite.write(b"CHAIN-2");

        assert!(written.is_ok(), "{written:?}");
        let said = warnings.text();
        assert!(
            said.contains("WARN") && said.contains("permissions were not given back"),
            "{said}"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A pair's writes stop at the first that fails, so the parts after it keep their content (the
    /// old pair stays whole only when the first write is refused before it changed anything), and
    /// the pair is held; writes that all succeed write the pair.
    #[test]
    fn a_pair_stops_at_the_first_write_that_fails() {
        let attempts = std::cell::RefCell::new(Vec::new());
        let step = |file: &'static str, fails: bool| {
            let attempts = &attempts;
            move || {
                attempts.borrow_mut().push(file);
                if fails {
                    Err(std::io::Error::other("no space left on the device"))
                } else {
                    Ok(())
                }
            }
        };

        let pair = super::write_in_turn(
            "c",
            vec![
                ("/tls/chain.pem", step("/tls/chain.pem", true)),
                ("/tls/key.pem", step("/tls/key.pem", false)),
            ],
        );
        assert!(matches!(pair, super::Pair::Held));
        assert_eq!(
            *attempts.borrow(),
            ["/tls/chain.pem"],
            "the key is not written after the chain's write failed"
        );

        attempts.borrow_mut().clear();
        let pair = super::write_in_turn(
            "c",
            vec![
                ("/tls/chain.pem", step("/tls/chain.pem", false)),
                ("/tls/key.pem", step("/tls/key.pem", false)),
            ],
        );
        assert!(matches!(pair, super::Pair::Written));
        assert_eq!(*attempts.borrow(), ["/tls/chain.pem", "/tls/key.pem"]);
    }

    /// Spec H06 decision 10c: a certificate file is filled before its process
    /// starts (asked of One just in time), with the mode the file asks for; an edge state that
    /// delivers a renewal rewrites both files in place (the very files the container mounts),
    /// then signals the process once; the same certificate again writes and signals nothing; a
    /// certificate delivered to another process is not written; a replica started later gets
    /// the latest from memory; a host One holds none for starts nothing, saying so.
    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "one flow, start to end")]
    async fn a_delivered_certificate_is_written_into_its_files_and_again_on_renewal() {
        use ever_one_edge_api::{CertificateBundle, DeliverTo};
        use ever_one_node_proto::runtime::{FileCertificate, FileSpec};

        let scratch = std::env::temp_dir().join(format!("one-delivered-{}", ulid::Ulid::new()));
        let files = scratch.join("run");
        let table = format!("tmpfs {} tmpfs rw,nosuid 0 0\n", files.display());
        let engine = Arc::new(FakeEngine::new());
        let w = Workloads::new(engine.clone(), Some(&scratch.join("state")))
            .with_files_dir(&files, Some(table));
        let one = Arc::new(CertificateOne(std::sync::Mutex::new(Vec::new())));
        w.set_asker(one.clone());
        let file = |path: &str, host: &str, key: bool| FileSpec {
            path: path.into(),
            mode: if key { 0o600 } else { 0o444 },
            uid: None,
            gid: None,
            content: None,
            secret: None,
            certificate: Some(FileCertificate {
                host: host.into(),
                key,
                signal: key.then(|| "SIGHUP".to_owned()),
            }),
        };
        let mut a = process("res_a", "rel_1", "prod", 1);
        a.files = vec![
            file("/tls/chain.pem", "db.example.com", false),
            file("/tls/key.pem", "db.example.com", true),
        ];
        w.apply(&state(1, vec![a.clone()])).await.unwrap();
        let asked = one.0.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "asked once for the host: {asked:?}");
        assert_eq!(
            (&asked[0]["host"], &asked[0]["process"]),
            (
                &serde_json::json!("db.example.com"),
                &serde_json::json!("web")
            )
        );
        let spec = engine.spec(&a.container_name(0)).unwrap();
        let (chain, key) = (spec.mounts[0].source.clone(), spec.mounts[1].source.clone());
        let read = |path: &str| std::fs::read_to_string(path).unwrap();
        assert_eq!(
            (read(&chain), read(&key)),
            ("CHAIN-0".into(), "KEY-0".into())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = engine.take_calls();
        let to = |process: &str| {
            vec![
                DeliverTo {
                    process: process.into(),
                    path: "/tls/chain.pem".into(),
                },
                DeliverTo {
                    process: process.into(),
                    path: "/tls/key.pem".into(),
                },
            ]
        };
        let bundle = |id: &str, host: &str, n: u8, deliver_to| CertificateBundle {
            id: id.into(),
            hosts: vec![host.into()],
            chain_pem: format!("CHAIN-{n}"),
            key_pem: format!("KEY-{n}"),
            deliver_to,
        };
        let signals = |engine: &FakeEngine| {
            engine
                .take_calls()
                .into_iter()
                .filter(|c| c.starts_with("signal "))
                .collect::<Vec<_>>()
        };
        // The same certificate as at the start: nothing written, nothing signalled.
        w.deliver(&bundle("crt_0", "db.example.com", 0, to(&a.key())))
            .await;
        assert!(signals(&engine).is_empty());
        // A renewal: both files rewritten in place, then one signal.
        w.deliver(&bundle("crt_2", "db.example.com", 2, to(&a.key())))
            .await;
        assert_eq!(
            (read(&chain), read(&key)),
            ("CHAIN-2".into(), "KEY-2".into())
        );
        assert_eq!(
            signals(&engine),
            vec![format!("signal {} SIGHUP", a.container_name(0))]
        );
        // Another process's certificate is not written here.
        w.deliver(&bundle(
            "crt_9",
            "other.example.com",
            9,
            to("prod/res_b/web"),
        ))
        .await;
        assert_eq!(read(&key), "KEY-2");
        assert!(signals(&engine).is_empty());
        // A replica started later gets the latest from memory, asking nothing.
        let mut two = a.clone();
        two.replicas = 2;
        w.apply(&state(2, vec![two.clone()])).await.unwrap();
        let second = engine.spec(&two.container_name(1)).unwrap();
        assert_eq!(read(&second.mounts[1].source), "KEY-2");
        assert_eq!(one.0.lock().unwrap().len(), 1);
        // One holds none for the host: the process does not start, and says why.
        let mut b = process("res_b", "rel_9", "prod", 1);
        b.files = vec![file("/tls/key.pem", "none.example.com", true)];
        let refused = w.apply(&state(3, vec![b.clone()])).await.unwrap_err();
        assert!(
            matches!(&refused, ApplyError::Secret(why) if why.contains("no-certificate: none.example.com")),
            "{refused:?}"
        );
        assert!(engine.spec(&b.container_name(0)).is_none());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A process whose two files take a certificate's pair, started with `CHAIN-0` and `KEY-0`:
    /// `/tls/chain.pem` (0o444) and `/tls/key.pem` (0o600, naming `SIGHUP`), in that order.
    struct PairOnDisk {
        scratch: std::path::PathBuf,
        engine: Arc<FakeEngine>,
        w: Workloads,
        process: String,
        container: String,
        chain: String,
        key: String,
    }

    impl PairOnDisk {
        async fn start(tag: &str) -> Self {
            use ever_one_node_proto::runtime::{FileCertificate, FileSpec};

            let scratch = std::env::temp_dir().join(format!("one-{tag}-{}", ulid::Ulid::new()));
            let files = scratch.join("run");
            let table = format!("tmpfs {} tmpfs rw,nosuid 0 0\n", files.display());
            let engine = Arc::new(FakeEngine::new());
            let w = Workloads::new(engine.clone(), Some(&scratch.join("state")))
                .with_files_dir(&files, Some(table));
            w.set_asker(Arc::new(CertificateOne(std::sync::Mutex::new(Vec::new()))));
            let file = |path: &str, key: bool| FileSpec {
                path: path.into(),
                mode: if key { 0o600 } else { 0o444 },
                uid: None,
                gid: None,
                content: None,
                secret: None,
                certificate: Some(FileCertificate {
                    host: "db.example.com".into(),
                    key,
                    signal: key.then(|| "SIGHUP".to_owned()),
                }),
            };
            let mut a = process("res_a", "rel_1", "prod", 1);
            a.files = vec![file("/tls/chain.pem", false), file("/tls/key.pem", true)];
            w.apply(&state(1, vec![a.clone()])).await.unwrap();
            let spec = engine.spec(&a.container_name(0)).unwrap();
            let (chain, key) = (spec.mounts[0].source.clone(), spec.mounts[1].source.clone());
            let _ = engine.take_calls();
            Self {
                scratch,
                engine,
                w,
                process: a.key(),
                container: a.container_name(0),
                chain,
                key,
            }
        }

        /// A certificate for the pair's host, `CHAIN-<n>` and `KEY-<n>`, delivered to both files.
        fn renewal(&self, n: u8) -> ever_one_edge_api::CertificateBundle {
            ever_one_edge_api::CertificateBundle {
                id: format!("crt_{n}"),
                hosts: vec!["db.example.com".into()],
                chain_pem: format!("CHAIN-{n}"),
                key_pem: format!("KEY-{n}"),
                deliver_to: ["/tls/chain.pem", "/tls/key.pem"]
                    .into_iter()
                    .map(|path| ever_one_edge_api::DeliverTo {
                        process: self.process.clone(),
                        path: path.into(),
                    })
                    .collect(),
            }
        }

        /// The signals sent since the last look.
        fn signals(&self) -> Vec<String> {
            self.engine
                .take_calls()
                .into_iter()
                .filter(|c| c.starts_with("signal "))
                .collect()
        }

        /// The reload the pair asks for, sent once.
        fn one_reload(&self) -> Vec<String> {
            vec![format!("signal {} SIGHUP", self.container)]
        }
    }

    impl Drop for PairOnDisk {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.scratch);
        }
    }

    /// What is logged at warn and above on this thread while it lives (a `#[tokio::test]` runs
    /// on the thread that started it).
    struct Warnings {
        text: Arc<std::sync::Mutex<Vec<u8>>>,
        _guard: tracing::subscriber::DefaultGuard,
    }

    impl Warnings {
        fn capture() -> Self {
            struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Sink {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let text = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = text.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || Sink(sink.clone()))
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            Self {
                text,
                _guard: tracing::subscriber::set_default(subscriber),
            }
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.text.lock().unwrap()).into_owned()
        }
    }

    /// H06 decision 10c, both parts written, then one reload. A renewal whose chain cannot be
    /// opened for writing writes no part: the files keep the old pair, which matches, and the
    /// process is not reloaded. The same certificate delivered again writes both, and reloads once.
    /// A renewal of the chain alone reloads too: the key's file, already current, names the reload.
    /// A part whose file is gone holds the pair too, and is not created.
    #[tokio::test]
    async fn a_renewal_with_a_part_not_written_holds_its_reload_until_both_are() {
        let pair = PairOnDisk::start("held").await;
        let read = |path: &str| std::fs::read_to_string(path).unwrap();
        let renewal = pair.renewal(2);
        // The chain's file cannot be opened for writing (a directory stands in its place): no
        // part is written, and the process is not reloaded.
        std::fs::remove_file(&pair.chain).unwrap();
        std::fs::create_dir(&pair.chain).unwrap();
        pair.w.deliver(&renewal).await;
        assert_eq!(read(&pair.key), "KEY-0", "the key is not written alone");
        assert!(pair.signals().is_empty(), "no reload with half a pair");
        // The chain's file can be written again: the same certificate writes both, then one
        // reload.
        std::fs::remove_dir(&pair.chain).unwrap();
        std::fs::write(&pair.chain, "CHAIN-0").unwrap();
        pair.w.deliver(&renewal).await;
        assert_eq!(
            (read(&pair.chain), read(&pair.key)),
            ("CHAIN-2".into(), "KEY-2".into())
        );
        assert_eq!(pair.signals(), pair.one_reload());
        // Once both are there, the same certificate writes and reloads nothing.
        pair.w.deliver(&renewal).await;
        assert!(pair.signals().is_empty());
        // The chain alone changes (the same key): it is written, and the reload the key's file
        // names is sent.
        pair.w
            .deliver(&ever_one_edge_api::CertificateBundle {
                chain_pem: "CHAIN-4".into(),
                ..renewal.clone()
            })
            .await;
        assert_eq!(read(&pair.chain), "CHAIN-4");
        assert_eq!(pair.signals(), pair.one_reload());
        // The chain's file is gone (the running container's mount still shows the old chain):
        // the next renewal writes no part, creates no chain, and reloads nothing.
        std::fs::remove_file(&pair.chain).unwrap();
        pair.w.deliver(&pair.renewal(3)).await;
        assert_eq!(read(&pair.key), "KEY-2", "the key is not written alone");
        assert!(!std::path::Path::new(&pair.chain).exists());
        assert!(pair.signals().is_empty(), "no reload with a part gone");
    }

    /// A part refused (the key's file is a directory) leaves every part as it was: the chain,
    /// opened first and made writable by its owner for the write, keeps its content and gets
    /// its mode back.
    #[tokio::test]
    async fn a_pair_with_a_part_refused_leaves_every_part_as_it_was() {
        let pair = PairOnDisk::start("refused").await;
        std::fs::remove_file(&pair.key).unwrap();
        std::fs::create_dir(&pair.key).unwrap();

        pair.w.deliver(&pair.renewal(2)).await;

        assert_eq!(std::fs::read_to_string(&pair.chain).unwrap(), "CHAIN-0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&pair.chain).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o444, "the chain's mode is given back");
        }
        assert!(pair.signals().is_empty());
    }

    /// A pair whose key's file is gone (the part that names the reload) is not written, and a
    /// warning names the missing file: no reload is held without a signal, so nothing else
    /// would say so.
    #[tokio::test]
    async fn a_pair_whose_key_is_gone_is_not_written_and_says_so() {
        let pair = PairOnDisk::start("gone-key").await;
        std::fs::remove_file(&pair.key).unwrap();
        let warnings = Warnings::capture();

        pair.w.deliver(&pair.renewal(2)).await;

        assert_eq!(std::fs::read_to_string(&pair.chain).unwrap(), "CHAIN-0");
        assert!(pair.signals().is_empty());
        let said = warnings.text();
        assert!(
            said.contains("WARN") && said.contains("/tls/key.pem") && said.contains("missing"),
            "{said}"
        );
    }

    #[test]
    fn pressure_starts_at_eighty_percent() {
        assert!(!super::under_pressure(None));
        assert!(!super::under_pressure(Some((100, 21))));
        assert!(super::under_pressure(Some((100, 20))));
    }
}
