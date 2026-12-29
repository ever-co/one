//! `ever-one connect` — the long-lived agent on a BYO, managed or connected-cloud server (FR-010).
//!
//! It authenticates with its **server token**, heartbeats, and long-polls the platform for work of
//! the runner `byo:<server>`. Each job arrives once with its complete environment and runs exactly
//! as on any other runner — a child `ever-one runner` process with only that environment (or, for
//! tests, the agent loop in-process). When a job exits the agent reports its exit code; an `end`
//! request stops it. Nothing the agent is given outlives the job: environments live in memory only.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{AgentConfig, AgentError};
use ever_one_node_proto::command::PROBE_RUN;

/// Where to connect, with what.
#[derive(Clone)]
pub struct ConnectConfig {
    /// The platform's public URL.
    pub url: String,
    /// The server token (shown once when a BYO server was added); empty when enrolling.
    pub token: String,
    /// A single-use enrolment token (servers the platform created), exchanged on first connect.
    pub enroll: Option<String>,
    /// Where the exchanged token is kept across restarts (`ONE_AGENT_STATE`).
    pub state_dir: Option<PathBuf>,
    /// Run jobs inside this process (tests) instead of as child processes.
    pub in_process: bool,
    /// The link to the platform (spec 025 / H04): `ONE_AGENT_LINK` = `auto` (the default),
    /// `ws`, `long-poll` or `off`.
    pub link: crate::link::Transport,
    /// Where the node's facts are read from (`ONE_AGENT_HOST_ROOT`, `ONE_AGENT_ENGINE_SOCKET`).
    pub probe: crate::facts::Probe,
    /// Command handlers beyond the agent's own (`facts`, `engine.info`): what the node runtime
    /// and later specs add. What is registered is what the agent advertises.
    pub handlers: crate::link::Handlers,
    /// The link's outbox: producers of logs, metrics and events push here.
    pub outbox: Arc<crate::link::Outbox>,
    /// The container engine workloads run on: the host's (its socket) when absent; an
    /// in-process engine for tests.
    pub engine: Option<Arc<dyn crate::engine::Engine>>,
    /// An MMDB `GeoIP` database the operator supplies (`ONE_AGENT_GEOIP_MMDB`; none is bundled):
    /// the edge's traffic minutes then count countries (spec 037 / H16 decision 21).
    pub geoip: Option<PathBuf>,
}

impl std::fmt::Debug for ConnectConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectConfig")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("enroll", &self.enroll.as_ref().map(|_| "<redacted>"))
            .field("state_dir", &self.state_dir)
            .field("in_process", &self.in_process)
            .field("link", &self.link)
            .field("geoip", &self.geoip)
            .finish_non_exhaustive()
    }
}

impl ConnectConfig {
    /// From `ONE_AGENT_URL` plus `ONE_AGENT_TOKEN`, or `ONE_AGENT_ENROLL` (with `ONE_AGENT_STATE`
    /// to keep the exchanged token).
    ///
    /// # Errors
    /// [`AgentError::Config`] without a URL, or without any way to authenticate.
    pub fn from_env(env: &BTreeMap<String, String>) -> Result<Self, AgentError> {
        let get = |k: &str| env.get(k).filter(|v| !v.trim().is_empty()).cloned();
        let url = get("ONE_AGENT_URL")
            .ok_or_else(|| AgentError::Config("ONE_AGENT_URL is not set".into()))?;
        let cfg = Self {
            url: url.trim_end_matches('/').to_owned(),
            token: get("ONE_AGENT_TOKEN").unwrap_or_default(),
            enroll: get("ONE_AGENT_ENROLL"),
            state_dir: get("ONE_AGENT_STATE").map(PathBuf::from),
            in_process: false,
            link: match get("ONE_AGENT_LINK") {
                None => crate::link::Transport::Auto,
                Some(mode) => crate::link::Transport::parse(&mode).ok_or_else(|| {
                    AgentError::Config(
                        "ONE_AGENT_LINK is `auto`, `ws`, `long-poll` or `off`".into(),
                    )
                })?,
            },
            probe: crate::facts::Probe::from_env(env),
            handlers: crate::link::Handlers::new(),
            outbox: Arc::new(crate::link::Outbox::new()),
            engine: None,
            geoip: get("ONE_AGENT_GEOIP_MMDB").map(PathBuf::from),
        };
        if cfg.token.is_empty() && cfg.enroll.is_none() && cfg.stored_token().is_none() {
            return Err(AgentError::Config(
                "set ONE_AGENT_TOKEN (or ONE_AGENT_ENROLL for a platform-created server)".into(),
            ));
        }
        Ok(cfg)
    }

    fn token_file(&self) -> Option<PathBuf> {
        self.state_dir.as_ref().map(|d| d.join("token"))
    }

    fn stored_token(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.token_file()?).ok()?;
        let token = text.trim().to_owned();
        (!token.is_empty()).then_some(token)
    }

    /// Keeps the token across restarts: written to a temporary file (0600) and renamed into
    /// place, so a crash never leaves half a token. A failure is reported loudly — the agent works
    /// until it restarts, then needs a new token.
    fn store_token(&self, token: &str) {
        let Some(path) = self.token_file() else {
            return;
        };
        let written = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, token)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = written {
            tracing::error!(
                path = %path.display(),
                error = %e,
                "could not keep the server token: this agent will need a new token after a restart"
            );
        }
    }
}

fn info(boot: &str, host: &ever_one_node_proto::Facts) -> Value {
    json!({
        "memory_mib": host.memory_mib,
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        // The host probe's numbers (the same as the link's facts), the process's view otherwise.
        "cpus": host.cpus.map_or_else(
            || std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            |n| usize::try_from(n).unwrap_or(1),
        ),
        "hostname": host.hostname.clone().unwrap_or_else(|| {
            std::env::var("HOSTNAME")
                .or_else(|_| std::env::var("COMPUTERNAME"))
                .unwrap_or_default()
        }),
        "boot": boot,
    })
}

type Jobs = Arc<Mutex<HashMap<String, CancellationToken>>>;

/// The token to use: the configured one, a stored one, or one exchanged for the enrolment token.
async fn resolve_token(
    cfg: &ConnectConfig,
    http: &reqwest::Client,
    cancel: &CancellationToken,
) -> Option<String> {
    if !cfg.token.is_empty() {
        return Some(cfg.token.clone());
    }
    if let Some(token) = cfg.stored_token() {
        return Some(token);
    }
    let enroll = cfg.enroll.as_ref()?;
    while !cancel.is_cancelled() {
        let answer = http
            .post(format!("{}/v1/compute/agent/enroll", cfg.url))
            .bearer_auth(enroll)
            .send()
            .await;
        match answer {
            Ok(r) if r.status().is_success() => {
                let token = r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_owned));
                if let Some(token) = token {
                    cfg.store_token(&token);
                    return Some(token);
                }
            }
            Ok(r) if r.status().as_u16() == 401 => {
                tracing::error!(
                    "the enrolment token was refused (used or expired); retrying in 60 s"
                );
                pause(cancel, 60).await;
                continue;
            }
            Ok(r) => tracing::warn!(status = %r.status(), "enrolment failed; retrying"),
            Err(e) => tracing::warn!(error = %e.without_url(), "enrolment failed; retrying"),
        }
        pause(cancel, 5).await;
    }
    None
}

/// `apply` and `observe` (spec 026 / H05), when the host has a container engine: an agent without
/// one does not advertise them, so One never sends them. The reconcile also runs on its own every
/// [`crate::workloads::RECONCILE_EVERY`], linked or not (H04). The link's runtime as an asker once
/// it exists: the workloads are built before it (their pulls ask One for credentials, spec 026
/// decision 19). It holds the runtime weakly: the runtime's handlers hold the workloads and the
/// builds, which hold this, so a strong hold would keep all of them (and an in-process agent's
/// scratch directories) alive after the link lets go.
#[derive(Default)]
struct LateAsker(std::sync::OnceLock<std::sync::Weak<crate::link::Runtime>>);

#[async_trait::async_trait]
impl crate::link::Asker for LateAsker {
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, crate::link::AskError> {
        match self.0.get().and_then(std::sync::Weak::upgrade) {
            Some(runtime) => crate::link::Asker::ask(runtime.as_ref(), kind, payload).await,
            None => Err(crate::link::AskError::NotAnswered(kind.to_owned())),
        }
    }
}

/// The node's container engine: the one given (tests, the sandbox), else the socket's.
fn node_engine(cfg: &ConnectConfig) -> Option<Arc<dyn crate::engine::Engine>> {
    if let Some(engine) = &cfg.engine {
        return Some(engine.clone());
    }
    if !cfg.probe.engine_socket.exists() {
        return None;
    }
    match crate::engine::docker::DockerEngine::connect(&cfg.probe.engine_socket) {
        // A command run inside a replica is signalled through the agent's image where the agent
        // runs in a container (spec 040).
        Ok(engine) => Some(Arc::new(
            engine.with_helper_image(cfg.probe.agent_image.clone()),
        )),
        Err(e) => {
            tracing::warn!(error = %e, "workloads: the container engine is not usable");
            None
        }
    }
}

/// Builds on the node (spec 032 / H11), where it has a container engine: buildkitd and a client
/// container per build. An in-process agent keeps its build files in a scratch directory. The
/// `image` driver (spec 034 / H13 decision 8): the volume helper in this process where the agent
/// sees the host as its own root (the binary packaging, on Linux), in one-shot containers of the
/// agent's image otherwise; none when the container packaging does not name its image
/// (`ONE_AGENT_IMAGE`).
fn image_driver(
    probe: &crate::facts::Probe,
    engine: &Arc<dyn crate::engine::Engine>,
) -> Option<Arc<crate::volumes::image::ImageDriver>> {
    use crate::volumes::image::{Helper, ImageDriver, InContainer, InProcess};
    let helper: Arc<dyn Helper> = if probe.root == std::path::Path::new("/") {
        if !cfg!(target_os = "linux") {
            return None;
        }
        Arc::new(InProcess)
    } else {
        Arc::new(InContainer::new(engine.clone(), probe.agent_image.clone()?))
    };
    Some(Arc::new(ImageDriver::new(helper)))
}

/// The `image` volumes at the agent's start (spec 034 / H13). Encrypted volumes' keys come from
/// One over the link, just in time. A mount does not outlive the host: every image
/// volume is opened again now, and one that cannot be stays closed (nothing starts on it). An
/// encrypted one stays `locked` until its key comes: tried again every few seconds, so it opens
/// soon after the link returns (decision 20).
fn open_image_volumes(
    images: &Arc<crate::volumes::image::ImageDriver>,
    engine: &Arc<dyn crate::engine::Engine>,
    asker: &Arc<LateAsker>,
    cancel: &CancellationToken,
) {
    images.set_key_source(Arc::new(crate::volumes::image::LinkKeys(asker.clone())));
    let (images, engine, cancel) = (images.clone(), engine.clone(), cancel.clone());
    tokio::spawn(async move {
        for (name, why) in images.reopen(engine.as_ref()).await {
            tracing::warn!(volume = %name, error = %why, "volumes: an image volume did not open");
        }
        loop {
            tokio::select! {
                () = tokio::time::sleep(crate::volumes::image::UNLOCK_EVERY) => {}
                () = cancel.cancelled() => return,
            }
            for (name, why) in images.unlock(engine.as_ref()).await {
                tracing::debug!(volume = %name, error = %why, "volumes: still locked");
            }
        }
    });
}

/// The facts the link reports: the probe's, what this agent can hold (spec 034 / H13), what it
/// builds, and its edge's modules (spec 027 / H06; an edge runs only beside an engine on unix). The
/// one source of them: `hello`, the `facts` command and the probe loop's `facts` event all read it,
/// so a change of the host's facts never drops what `hello` said.
fn node_facts(
    cfg: &ConnectConfig,
    engine: bool,
    builds: Option<&Arc<crate::build::Builds>>,
) -> Arc<dyn crate::facts::FactsSource> {
    let edge = (cfg!(unix) && engine)
        .then(|| crate::edge::fact(crate::edge::MODULES))
        .flatten();
    link_facts(
        crate::edge::WithEdge::new(cfg.probe.clone(), edge),
        cfg.engine.is_some(),
        crate::volumes::facts(&cfg.probe, engine),
        builds.map(|b| b.fact()),
    )
}

/// How long the engine may go without answering before what the node builds leaves its facts: the
/// first reading at least 30 s after the last answer leaves it out, so 30 to 40 s at a probe tick
/// of 10 s, as One counts a run of the same probe's readings over 30 s before it calls a finding
///. One slow answer leaves `extra.build` as it was; an engine that stops takes it
/// away 30 to 40 s after its last answer (20 to 40 s after it stops, its last answer 0 to 10 s
/// before).
const BUILD_GRACE: Duration = Duration::from_secs(30);

/// The fact naming what this agent runs of jobs (`extra.jobs`, spec 040).
const JOBS_FACT: &str = "jobs";

/// `host`'s facts with the volumes this agent can hold (`extra.volumes`) and what it builds
/// (`extra.build`), the latter only once the engine has answered and while it answers. The engine
/// answers when the reading names it (`Facts::engine`, read from its socket at every reading); an
/// engine `given` to the agent in its process (tests) has no socket to read, and answers while the
/// agent runs.
pub(crate) fn link_facts<F: crate::facts::FactsSource + 'static>(
    host: F,
    given: bool,
    volumes: Option<ever_one_node_proto::volume::VolumeFacts>,
    build: Option<serde_json::Value>,
) -> Arc<dyn crate::facts::FactsSource> {
    Arc::new(EngineBacked {
        facts: crate::build::WithBuild::new(crate::volumes::WithVolumes::new(host, volumes), build),
        given,
        answered: Mutex::new(None),
    })
}

/// Facts that leave out what the node builds until the engine first answers and once it has not
/// answered for [`BUILD_GRACE`], so One starts no build there, and give it back at the engine's
/// next answer.
/// The volumes stay: they say what the agent can hold, and without them One's node target falls
/// back to `dir` volumes and would place new volumes there without the image driver or
/// encryption. The link's paths (`hello`, the `facts` command, the probe loop's
/// event) share one, and so one grace.
struct EngineBacked<F> {
    facts: F,
    given: bool,
    /// When the engine last answered: at the last reading that named it; `None` until one does, so
    /// a link whose first reading finds the engine slow or still starting reports no build.
    answered: Mutex<Option<tokio::time::Instant>>,
}

#[async_trait::async_trait]
impl<F: crate::facts::FactsSource> crate::facts::FactsSource for EngineBacked<F> {
    async fn facts(&self) -> ever_one_node_proto::Facts {
        let mut facts = self.facts.facts().await;
        // This agent runs a command inside a ready replica (spec 040 decision 16) and host tasks
        // (decision 27: a process of the host, or the helper of the container packaging, which
        // always names its image): One sends them only where it says so (`extra.jobs`).
        facts.extra.insert(
            JOBS_FACT.to_owned(),
            serde_json::json!({ "exec": true, "host": true }),
        );
        if self.given {
            return facts;
        }
        let now = tokio::time::Instant::now();
        let mut answered = self.answered.lock().unwrap_or_else(PoisonError::into_inner);
        if facts.engine.is_some() {
            *answered = Some(now);
        } else if answered.is_none_or(|at| now.duration_since(at) >= BUILD_GRACE) {
            facts.extra.remove(ever_one_build_api::node::FACT);
        }
        facts
    }
}

fn node_builds(
    cfg: &ConnectConfig,
    engine: Option<&Arc<dyn crate::engine::Engine>>,
    asker: Arc<dyn crate::link::Asker>,
) -> Option<Arc<crate::build::Builds>> {
    let engine = engine?.clone();
    let host = cfg.probe.host();
    let host = crate::build::Host {
        cpus: host.cpus.unwrap_or(1),
        memory_mib: host.memory_mib.unwrap_or(1024),
    };
    let builds = crate::build::Builds::new(engine, asker, crate::build::Layout::on_node(), host);
    // In this process (tests), a scratch directory of its own, gone with the builds.
    Some(Arc::new(if cfg.in_process {
        builds.with_scratch_layout()
    } else {
        builds
    }))
}

fn build_handlers(builds: Option<&Arc<crate::build::Builds>>) -> crate::link::Handlers {
    let mut handlers = crate::link::Handlers::new();
    for (name, handler) in builds.map(crate::build::handlers).unwrap_or_default() {
        handlers = handlers.with(name, handler);
    }
    handlers
}

/// The workloads' background loops: reconcile, prune, supervise, the output follower (spec 037 /
/// H16) and the measurements; the measurements' ring, for `metrics.ring`.
fn spawn_workload_loops(
    cfg: &ConnectConfig,
    workloads: &Arc<crate::workloads::Workloads>,
    engine: &Arc<dyn crate::engine::Engine>,
    policy: Arc<crate::policy::Policy>,
    cancel: &CancellationToken,
) -> crate::metrics::SharedRing {
    tokio::spawn(reconcile_loop(workloads.clone(), cancel.clone()));
    tokio::spawn(prune_loop(
        workloads.clone(),
        cfg.probe.clone(),
        cancel.clone(),
    ));
    tokio::spawn(supervise_loop(
        workloads.clone(),
        cfg.outbox.clone(),
        cancel.clone(),
    ));
    // What the workloads write goes to One, while the policy says so.
    tokio::spawn(crate::follow::follow_loop(
        engine.clone(),
        cfg.outbox.clone(),
        policy.clone(),
        cancel.clone(),
    ));
    // A ring of 10-s points; a minute shipped.
    let ring: crate::metrics::SharedRing = Arc::default();
    tokio::spawn(crate::metrics::metrics_loop(
        engine.clone(),
        Arc::new(crate::metrics::HostFiles),
        ring.clone(),
        cfg.outbox.clone(),
        policy,
        cancel.clone(),
    ));
    ring
}

fn workload_handlers(
    cfg: &ConnectConfig,
    engine: Option<Arc<dyn crate::engine::Engine>>,
    cancel: &CancellationToken,
    asker: Arc<LateAsker>,
    policy: Arc<crate::policy::Policy>,
    ledger: Arc<crate::artefacts::Ledger>,
) -> crate::link::Handlers {
    let handlers = crate::link::Handlers::new();
    let Some(engine) = engine else {
        return handlers;
    };
    // Bind volumes (spec 034 / H13) are checked as the host sees itself, away from the agent's
    // own socket and state.
    let host = crate::bind::HostPaths {
        root: cfg.probe.root.clone(),
        deny: [
            Some(cfg.probe.engine_socket.as_path()),
            cfg.state_dir.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|p| p.to_str().map(str::to_owned))
        .collect(),
    };
    // The `image` driver (spec 034 / H13 decision 8): the volume helper in this process in the
    // binary packaging, in one-shot containers of the agent's own image otherwise; none when the
    // container packaging does not say which image it runs.
    let images = image_driver(&cfg.probe, &engine);
    let mut workloads =
        crate::workloads::Workloads::new(engine.clone(), cfg.state_dir.as_deref()).with_host(host);
    // In this process (tests), the processes' files go to a scratch directory that stands in for
    // the node's tmpfs, as the builds' layout does; both go with the agent.
    if cfg.in_process {
        workloads = workloads.with_scratch_files();
    }
    if let Some(images) = &images {
        workloads = workloads.with_images(images.clone());
        open_image_volumes(images, &engine, &asker, cancel);
    }
    let workloads = Arc::new(workloads);
    workloads.set_asker(asker.clone());
    // One-off and system runs (spec 040 / H19): scratch directories in the agent's state. A
    // run's record lives in memory, so a `ever.run` container left from before this start has
    // none: it goes first.
    let runs = crate::runs::Runs::new(workloads.clone(), cfg.state_dir.clone())
        .with_host(cfg.probe.root.clone(), cfg.probe.agent_image.clone());
    start_jobs(&runs, &workloads, cfg, cancel);
    let ring = spawn_workload_loops(cfg, &workloads, &engine, policy.clone(), cancel);
    // Volumes (spec 034 / H13): the `volume.*` commands, over the same engine.
    let volumes = crate::volumes::Volumes::new(engine.clone(), cfg.probe.root.clone());
    let volumes = Arc::new(match images {
        Some(images) => volumes.with_images(images),
        None => volumes,
    });
    let mut handlers = handlers;
    for name in ever_one_node_proto::volume::COMMANDS {
        handlers = handlers.with(
            name,
            Arc::new(crate::volumes::VolumeCommand::new(volumes.clone(), name)),
        );
    }
    // The node's edge (spec 027 / H06) runs only where its container can; a node without public
    // ingress serves through One's relay, which it dials back per connection.
    #[cfg(unix)]
    let (handlers, changed) = {
        let (edge, gateway) = edge(
            cfg,
            engine,
            workloads.clone(),
            asker,
            policy,
            cancel,
            ledger,
        );
        with_edge(handlers, cfg, edge, gateway)
    };
    #[cfg(not(unix))]
    let changed: Option<Arc<tokio::sync::Notify>> = None;
    #[cfg(not(unix))]
    drop((engine, asker, policy, ledger));
    // One-off and system runs, and the server's built-in tasks (spec 040 / H19).
    let handlers = crate::runs::handlers(&runs)
        .into_iter()
        .chain(crate::server_tasks::handlers(&workloads, &cfg.probe.root))
        .fold(handlers, |all, (name, handler)| all.with(name, handler));
    handlers
        .with(
            ever_one_node_proto::command::APPLY,
            waking(
                Arc::new(crate::workloads::Apply(workloads.clone())),
                changed.as_ref(),
            ),
        )
        .with(
            ever_one_node_proto::job::JOBS_SUSPEND,
            Arc::new(crate::workloads::SuspendJobs(workloads.clone())),
        )
        .with(
            ever_one_node_proto::command::LOGS_RANGE,
            Arc::new(crate::workloads::LogsRange(workloads.clone())),
        )
        .with(
            ever_one_node_proto::command::METRICS_RING,
            Arc::new(crate::metrics::MetricsRing(ring)),
        )
        .with(
            ever_one_node_proto::command::IMAGES_LIST,
            Arc::new(crate::workloads::ImagesList(workloads.clone())),
        )
        .with(
            ever_one_node_proto::command::IMAGES_PREPULL,
            Arc::new(crate::workloads::ImagesPrepull(workloads.clone())),
        )
        .with(
            ever_one_node_proto::command::OBSERVE,
            Arc::new(crate::workloads::Observe(workloads)),
        )
}

/// The operator's `GeoIP` database, when one is given and reads.
#[cfg(unix)]
fn geoip(cfg: &ConnectConfig) -> Option<Arc<dyn crate::edge::traffic::Geo>> {
    let path = cfg.geoip.as_deref()?;
    match crate::edge::traffic::Mmdb::open(path) {
        Ok(db) => Some(Arc::new(db)),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e,
                "edge: the GeoIP database could not be read; countries are not counted");
            None
        }
    }
}

/// Scheduled jobs (spec 040 / H19): the runs a stopped agent left go first, then the scheduler
/// fires the applied jobs (catching up from its kept state), and its reports wait in the buffer on
/// disk until the link has sent them.
fn start_jobs(
    runs: &Arc<crate::runs::Runs>,
    workloads: &Arc<crate::workloads::Workloads>,
    cfg: &ConnectConfig,
    cancel: &CancellationToken,
) {
    let clock: Arc<dyn crate::jobs::Clock> = Arc::new(crate::jobs::SystemClock);
    let buffer = Arc::new(crate::jobs::ReportBuffer::open(
        cfg.state_dir.as_deref(),
        time::OffsetDateTime::now_utc(),
    ));
    tokio::spawn(crate::jobs::deliver_loop(
        buffer.clone(),
        cfg.outbox.clone(),
        clock.clone(),
        cancel.clone(),
    ));
    let scheduler = Arc::new(
        crate::jobs::Scheduler::new(
            runs.clone(),
            workloads.clone(),
            clock.clone(),
            Arc::new(crate::jobs::BufferedReports { buffer, clock }),
            ever_one_node_proto::job::MAX_CONCURRENT_DEFAULT,
        )
        .with_state_dir(cfg.state_dir.as_deref()),
    );
    let (runs, cancel) = (runs.clone(), cancel.clone());
    tokio::spawn(async move {
        runs.sweep().await;
        crate::jobs::schedule_loop(scheduler, cancel).await;
    });
}

/// The node's edge (spec 027 / H06): Caddy's container starts with the first `edge.apply` (or
/// the state kept from before a restart), never before, so a node that serves no route binds no
/// port. Upstreams follow readiness every [`crate::edge::REFRESH_EVERY`]. On Linux it also
/// runs the node's app gateway (spec 088): the second value.
#[cfg(unix)]
fn edge(
    cfg: &ConnectConfig,
    engine: Arc<dyn crate::engine::Engine>,
    workloads: Arc<crate::workloads::Workloads>,
    asker: Arc<LateAsker>,
    policy: Arc<crate::policy::Policy>,
    cancel: &CancellationToken,
    ledger: Arc<crate::artefacts::Ledger>,
) -> (Arc<crate::edge::Edge>, GatewayParts) {
    let config = crate::edge::container::Config::on_node(cfg.state_dir.as_deref());
    // Spec 088 decision 8: once the install made the edge's group, Caddy runs with it (a running
    // Caddy without it is made again only when it is down).
    #[cfg(target_os = "linux")]
    let config = config.with_edge_group(crate::edge::app_gateway::edge_gid(
        &cfg.probe.root.join("etc"),
    ));
    let admin: Arc<dyn ever_one_edge_caddy::Admin> = Arc::new(ever_one_edge_caddy::UnixAdmin::new(
        config.layout().admin_socket(),
    ));
    let provider = Arc::new(
        ever_one_edge_caddy::CaddyEdge::new(admin.clone(), config.layout())
            .with_modules(crate::edge::MODULES),
    );
    let socket = config.layout().access_socket();
    let gate_socket = config.layout().gate_socket();
    #[cfg(target_os = "linux")]
    let gateway_base = app_gateway_base(cfg, &config);
    #[cfg(target_os = "linux")]
    let (gateway_engine, gateway_front, gateway_workloads) =
        (engine.clone(), provider.clone(), workloads.clone());
    let start = Arc::new(crate::edge::container::CaddyStart::new(
        engine, admin, config,
    ));
    // Replaced replicas drain by what the edge still sends them (H05 decision 13).
    workloads.set_in_flight(Arc::new(crate::edge::EdgeInFlight(provider.clone())));
    let edge =
        crate::edge::Edge::new(provider, workloads, cfg.state_dir.as_deref()).starting_with(start);
    // The node ports of layer-4 routes, in the host's own firewall: only on the
    // host itself (its root is `/`), never under a mounted or test root.
    let edge = Arc::new(if cfg.probe.root == std::path::Path::new("/") {
        let firewall =
            crate::edge::firewall::HostFirewall::new(Arc::new(crate::edge::firewall::SystemExec));
        edge.with_ports(Arc::new(crate::edge::firewall::Ports::new(
            Arc::new(firewall),
            cfg.state_dir.as_deref(),
            Some(ledger),
        )))
    } else {
        edge
    });
    #[cfg(target_os = "linux")]
    let gateway = app_gateway_node(
        cfg,
        gateway_engine,
        gateway_front,
        Arc::new(NodeRoutes {
            edge: edge.clone(),
            workloads: gateway_workloads,
        }),
        gateway_base,
        cancel,
    );
    #[cfg(not(target_os = "linux"))]
    let gateway = GatewayParts::default();
    // The `platform` gate (decision 4a): listening before Caddy loads a state.
    let gate = Arc::new(crate::edge::gate::Gate::new(asker.clone()));
    let gating = cancel.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::edge::gate::listen(gate_socket, gate, gating).await {
            tracing::warn!(error = %e, "edge: the gate's socket could not be bound");
        }
    });
    // Certificates go to One and come back from it (decision 10a).
    edge.set_asker(asker);
    // Access lines (decision 3a): listening before Caddy loads a state, so it connects at once.
    // Each is also counted in its traffic minute (spec 037 / H16 decision 21).
    let traffic = Arc::new(crate::edge::traffic::Traffic::new(geoip(cfg)));
    tokio::spawn(crate::edge::traffic::ship_loop(
        traffic.clone(),
        cfg.outbox.clone(),
        policy,
        cancel.clone(),
    ));
    // A line leaves as a `request` record by its route's `access_log` (decision 21); the edge's
    // own answers (no route served) stay on the node.
    let outbox = cfg.outbox.clone();
    let listening = cancel.clone();
    let served = edge.clone();
    let sampler = std::sync::Mutex::new(crate::edge::access::Sampler::default());
    tokio::spawn(async move {
        let sink = move |line: crate::edge::access::AccessLine| {
            traffic.record(&line);
            let Some(mode) = served.access_log(&line.route) else {
                return;
            };
            let keep = sampler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .keep(&line, mode);
            if keep {
                outbox.logs(vec![crate::edge::access::log_line(&line)]);
            }
        };
        if let Err(e) = crate::edge::access::listen(socket, sink, listening).await {
            tracing::warn!(error = %e, "edge: the access-log socket could not be bound");
        }
    });
    let kept = edge.clone();
    let cancel = cancel.clone();
    tokio::spawn(async move {
        if let Err(e) = kept.restore().await {
            tracing::warn!(error = %e, "edge: the kept state could not be served");
        }
        crate::edge::refresh_loop(kept, cancel).await;
    });
    (edge, gateway)
}

/// `handlers` with the edge's commands and the app gateway's (spec 088, on Linux); `edge.apply`
/// wakes the gateway's networks. The second value wakes them after another command.
#[cfg(unix)]
fn with_edge(
    handlers: crate::link::Handlers,
    cfg: &ConnectConfig,
    edge: Arc<crate::edge::Edge>,
    gateway: GatewayParts,
) -> (crate::link::Handlers, Option<Arc<tokio::sync::Notify>>) {
    let handlers = handlers
        .with(
            ever_one_node_proto::command::EDGE_TUNNEL,
            Arc::new(crate::edge::tunnel::EdgeTunnel::new(&cfg.url, edge.clone())),
        )
        .with(
            ever_one_node_proto::command::EDGE_APPLY,
            waking(
                Arc::new(crate::edge::EdgeApply(edge)),
                gateway.changed.as_ref(),
            ),
        );
    let handlers = gateway
        .commands
        .into_iter()
        .fold(handlers, |all, (name, handler)| all.with(name, handler));
    (handlers, gateway.changed)
}

/// What the node's app gateway adds (spec 088): its commands, and what wakes its networks
/// once an apply of the edge or the workloads ran. Empty where it does not run.
#[cfg(unix)]
#[derive(Default)]
struct GatewayParts {
    commands: Vec<(&'static str, Arc<dyn crate::link::CommandHandler>)>,
    changed: Option<Arc<tokio::sync::Notify>>,
}

/// `inner`, waking `changed` once it ran (spec 088: the app gateway follows the routes).
fn waking(
    inner: Arc<dyn crate::link::CommandHandler>,
    changed: Option<&Arc<tokio::sync::Notify>>,
) -> Arc<dyn crate::link::CommandHandler> {
    if let Some(changed) = changed {
        Arc::new(Waking {
            inner,
            changed: changed.clone(),
        })
    } else {
        inner
    }
}

/// See [`waking`].
struct Waking {
    inner: Arc<dyn crate::link::CommandHandler>,
    changed: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl crate::link::CommandHandler for Waking {
    async fn handle(
        &self,
        command: &ever_one_node_proto::command::Command,
    ) -> ever_one_node_proto::command::Outcome {
        let outcome = self.inner.handle(command).await;
        self.changed.notify_one();
        outcome
    }

    fn is_task(&self) -> bool {
        self.inner.is_task()
    }

    async fn run_task(
        &self,
        command: &ever_one_node_proto::command::Command,
        task: &crate::link::TaskContext,
    ) -> ever_one_node_proto::command::Outcome {
        let outcome = self.inner.run_task(command, task).await;
        self.changed.notify_one();
        outcome
    }
}

/// The node's routes for its app gateway: the edge's and the workloads'.
#[cfg(target_os = "linux")]
struct NodeRoutes {
    edge: Arc<crate::edge::Edge>,
    workloads: Arc<crate::workloads::Workloads>,
}

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl crate::edge::app_gateway::apply::Routes for NodeRoutes {
    async fn inspect(
        &self,
        scopes: &[ever_one_node_proto::gateway::GatewayScope; 2],
    ) -> ([ever_one_node_proto::gateway::GatewayPlacement; 2], bool) {
        self.edge.gateway_scopes(scopes).await
    }

    async fn ways(&self) -> crate::edge::Ways {
        self.edge.ways().await
    }

    async fn networks_of(&self, process: &str) -> Vec<String> {
        self.workloads.networks_of(process).await
    }

    async fn containers_of(&self, process: &str, network: &str) -> Result<Vec<String>, String> {
        self.workloads
            .containers_of(process, network)
            .await
            .map_err(|e| e.to_string())
    }
}

/// The app gateway's config without its image, identity and link: the node's folders and
/// accounts.
#[cfg(target_os = "linux")]
fn app_gateway_base(
    cfg: &ConnectConfig,
    edge: &crate::edge::container::Config,
) -> crate::edge::app_gateway::Config {
    use crate::edge::app_gateway::{Config, Identity};
    let mut base = Config::on_node(
        edge,
        cfg.state_dir.as_deref(),
        String::new(),
        Identity {
            gateway: String::new(),
            workspace: String::new(),
            home: String::new(),
        },
    );
    base.etc = cfg.probe.root.join("etc");
    base
}

/// The node's app gateway (spec 088): what answers `app_gateway.apply` and `app_gateway.look`; after a
/// start, the gateway One asked for last serving again once the edge runs; and the one that serves
/// following its networks.
#[cfg(target_os = "linux")]
fn app_gateway_node(
    cfg: &ConnectConfig,
    engine: Arc<dyn crate::engine::Engine>,
    front: Arc<ever_one_edge_caddy::CaddyEdge>,
    routes: Arc<dyn crate::edge::app_gateway::apply::Routes>,
    base: crate::edge::app_gateway::Config,
    cancel: &CancellationToken,
) -> GatewayParts {
    use crate::edge::app_gateway::apply;
    use ever_one_node_proto::gateway::{APP_GATEWAY_APPLY, APP_GATEWAY_LOOK};
    let node = match apply::GatewayNode::new(engine, front, routes, base, &cfg.url, cancel.clone())
    {
        Ok(node) => Arc::new(node),
        Err(error) => {
            tracing::warn!(%error, "app gateway: this node cannot run one");
            return GatewayParts::default();
        }
    };
    let resuming = node.clone();
    let stop = cancel.clone();
    // The edge serves its kept state first; until it runs, the gateway waits (doubling to 5 min).
    tokio::spawn(async move {
        resuming.resume_until_served(&stop).await;
    });
    let following = node.clone();
    let stop = cancel.clone();
    tokio::spawn(async move {
        following.rejoin_until(&stop).await;
    });
    GatewayParts {
        changed: Some(node.changed()),
        commands: vec![
            (
                APP_GATEWAY_APPLY,
                Arc::new(apply::GatewayApplyCommand(node.clone())),
            ),
            (APP_GATEWAY_LOOK, Arc::new(apply::GatewayLookCommand(node))),
        ],
    }
}

/// Runs the reconcile every [`crate::workloads::RECONCILE_EVERY`] until `cancel`.
async fn reconcile_loop(workloads: Arc<crate::workloads::Workloads>, cancel: CancellationToken) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(crate::workloads::RECONCILE_EVERY) => {}
        }
        match workloads.reconcile().await {
            Ok(drift) if !drift.is_empty() => {
                tracing::warn!(corrected = drift.len(), "workloads: drift corrected");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "workloads: the reconcile failed"),
        }
    }
}

/// Prunes images when the engine's disk is above [`crate::workloads::PRUNE_ABOVE_PCT`] in use
/// (looked at every ten minutes) and every [`crate::workloads::PRUNE_EVERY`], until `cancel`.
async fn prune_loop(
    workloads: Arc<crate::workloads::Workloads>,
    probe: crate::facts::Probe,
    cancel: CancellationToken,
) {
    let mut last = tokio::time::Instant::now();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(Duration::from_secs(600)) => {}
        }
        let dir = crate::probes::data_dir(&probe);
        let due = last.elapsed() >= crate::workloads::PRUNE_EVERY
            || crate::workloads::under_pressure(crate::facts::space(&dir));
        if !due {
            continue;
        }
        last = tokio::time::Instant::now();
        match workloads.prune().await {
            Ok(removed) if !removed.is_empty() => {
                tracing::info!(removed = removed.len(), "workloads: images pruned");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "workloads: the prune failed"),
        }
    }
}

/// Runs the probes every [`crate::workloads::SUPERVISE_EVERY`] until `cancel`.
async fn supervise_loop(
    workloads: Arc<crate::workloads::Workloads>,
    outbox: Arc<crate::link::Outbox>,
    cancel: CancellationToken,
) {
    let mut last_snapshot: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(crate::workloads::SUPERVISE_EVERY) => {}
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if let Err(e) = workloads.supervise(now_ms, false).await {
            tracing::warn!(error = %e, "workloads: the probes could not run");
        }
        if let Err(e) = workloads.advance(now_ms).await {
            tracing::warn!(error = %e, "workloads: a rollout could not go on");
        }
        // State changes now; every workload's snapshot every five minutes (decision 12a).
        let snapshot =
            last_snapshot.is_none_or(|t| t.elapsed() >= crate::workloads::SNAPSHOT_EVERY);
        if snapshot {
            last_snapshot = Some(tokio::time::Instant::now());
        }
        match workloads.changes(snapshot).await {
            Ok(changes) => {
                for change in changes {
                    let event = ever_one_node_proto::frame::Event {
                        kind: ever_one_node_proto::runtime::WORKLOADS_OBSERVED.to_owned(),
                        at_ms: now_ms,
                        task: None,
                        data: serde_json::to_value(&change).unwrap_or_default(),
                    };
                    if !outbox.event(event) {
                        tracing::warn!(scope = %change.scope, "workloads: the status push was left out (the link is busy)");
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "workloads: the status could not be read"),
        }
    }
}

/// Starts the link next to the job poll, unless it is switched off. The handlers every agent has,
/// with or without an engine: the built-in ones and uptime checks from the node (`probe.run`, spec
/// 037 / H16).
fn always_on(
    cfg: &ConnectConfig,
    facts: Arc<dyn crate::facts::FactsSource>,
) -> crate::link::Handlers {
    crate::commands::builtin(&cfg.probe, facts)
        .with(PROBE_RUN, Arc::new(crate::uptime_probe::ProbeRun))
}

fn spawn_link(
    cfg: &ConnectConfig,
    boot: &str,
    identity: &crate::identity::Identity,
    cancel: &CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    (cfg.link != crate::link::Transport::Off).then(|| {
        // What the agent and its installer created on the host, for the uninstall.
        let ledger = Arc::new(crate::artefacts::Ledger::at(
            cfg.state_dir.as_deref(),
            &cfg.probe.root,
        ));
        if let Some(dir) = &cfg.state_dir
            && crate::uninstall::Mode::of(&ledger.all()) == crate::uninstall::Mode::HostService
        {
            ledger.record(
                crate::artefacts::Kind::Dir,
                &dir.to_string_lossy(),
                "the agent's state: identity, audit, tasks, desired state",
            );
        }
        let uninstall = crate::uninstall::Uninstall::new(
            ledger.clone(),
            Arc::new(crate::uninstall::SystemHost::new(
                &cfg.probe.root,
                &cfg.probe.engine_socket,
            )),
        );
        let update = crate::update::Update::new(
            &cfg.probe.root,
            cfg.state_dir.as_deref(),
            reqwest::Client::new(),
            Arc::new(crate::update::NodeReleaseKeys(identity.clone())),
            Arc::new(crate::update::SystemRestart::new(&cfg.probe.root)),
        );
        let asker = Arc::new(LateAsker::default());
        let engine = node_engine(cfg);
        let builds = node_builds(cfg, engine.as_ref(), asker.clone());
        let facts = node_facts(cfg, engine.is_some(), builds.as_ref());
        // The agent policy One pushes, kept in the state directory.
        let policy = Arc::new(crate::policy::Policy::at(cfg.state_dir.as_deref()));
        let runtime = crate::link::Runtime::new(
            always_on(cfg, facts.clone())
                .with(
                    ever_one_node_proto::command::AGENT_UNINSTALL,
                    Arc::new(uninstall),
                )
                .with(
                    ever_one_node_proto::command::POLICY_APPLY,
                    Arc::new(crate::policy::PolicyApplyHandler(policy.clone())),
                )
                .with(ever_one_node_proto::command::AGENT_UPDATE, Arc::new(update))
                .merge(workload_handlers(
                    cfg,
                    engine,
                    cancel,
                    asker.clone(),
                    policy.clone(),
                    ledger,
                ))
                .merge(build_handlers(builds.as_ref()))
                .merge(cfg.handlers.clone()),
            cfg.outbox.clone(),
        );
        let _ = asker.0.set(Arc::downgrade(&runtime));
        runtime.set_identity(identity.clone());
        runtime.set_audit(Arc::new(crate::audit::Audit::at(cfg.state_dir.as_deref())));
        // What a command may touch here, read-only mode from the policy.
        runtime.set_permissions(Arc::new(crate::permissions::Permissions::new(
            policy.clone(),
            cfg.state_dir.as_deref(),
        )));
        runtime.set_policy(policy);
        runtime.set_tasks(Arc::new(crate::link::Tasks::load(cfg.state_dir.as_deref())));
        // The boot trial: a new version confirms itself once it has been linked for a minute.
        if let Some(state) = cfg.state_dir.clone() {
            let (runtime, cancel) = (runtime.clone(), cancel.clone());
            tokio::spawn(async move {
                tokio::select! {
                    () = tokio::time::sleep(crate::update::CONFIRM_AFTER) => {}
                    () = cancel.cancelled() => return,
                }
                if runtime.clock_offset().is_some() {
                    crate::update::confirm(&state);
                }
            });
        }
        tokio::spawn(crate::probes::run(
            cfg.probe.clone(),
            facts.clone(),
            cfg.url.clone(),
            runtime.clone(),
            cancel.clone(),
        ));
        tokio::spawn(crate::link::run(
            crate::link::LinkConfig {
                url: cfg.url.clone(),
                token: cfg.token.clone(),
                boot: boot.to_owned(),
                role: ever_one_node_proto::frame::ROLE_NODE.to_owned(),
                transport: cfg.link,
                capabilities: BTreeMap::new(),
                facts,
                timing: crate::link::Timing::default(),
                identity: Some(identity.clone()),
            },
            runtime,
            cancel.clone(),
        ))
    })
}

/// The node's identity: a first certificate before the first `hello` (so the link proves the node
/// key at once), then its renewals in the background. A version on its boot trial counts this
/// start; past three unconfirmed starts the previous binary comes back.
fn start_trial(cfg: &ConnectConfig) {
    let Some(state) = &cfg.state_dir else {
        return;
    };
    let binary = cfg
        .probe
        .root
        .join(crate::update::BINARY.trim_start_matches('/'));
    let trial = crate::update::boot_trial(
        state,
        &binary,
        crate::update::current(),
        &crate::update::SystemRestart::new(&cfg.probe.root),
    );
    if trial != crate::update::Trial::None {
        tracing::info!(?trial, "update: boot trial");
    }
}

async fn start_identity(
    cfg: &ConnectConfig,
    http: &reqwest::Client,
    cancel: &CancellationToken,
) -> crate::identity::Identity {
    let identity = crate::identity::Identity::load(cfg.state_dir.as_deref());
    if cfg.link == crate::link::Transport::Off {
        return identity;
    }
    if identity.needs_certificate()
        && let Err(e) = identity.enroll(http, &cfg.url, &cfg.token).await
    {
        tracing::warn!(error = %e, "identity: linking with the token only for now");
    }
    tokio::spawn(certificates(
        http.clone(),
        cfg.url.clone(),
        cfg.token.clone(),
        identity.clone(),
        cancel.clone(),
    ));
    identity
}

/// Keeps the node's certificate current (decision 8): a first one now, then a renewal at two
/// thirds of its life. A failure is retried; the link works with the token meanwhile.
async fn certificates(
    http: reqwest::Client,
    url: String,
    token: String,
    identity: crate::identity::Identity,
    cancel: CancellationToken,
) {
    while !cancel.is_cancelled() {
        let wait = if identity.needs_certificate() {
            match identity.enroll(&http, &url, &token).await {
                Ok(()) => {
                    tracing::info!("identity: the node certificate is current");
                    identity.renew_in()
                }
                Err(e) => {
                    tracing::warn!(error = %e, "identity: no certificate yet; retrying in 5 minutes");
                    Duration::from_secs(300)
                }
            }
        } else {
            identity.renew_in()
        };
        tokio::select! {
            () = tokio::time::sleep(wait.max(Duration::from_secs(60))) => {}
            () = identity.wanted() => {}
            () = cancel.cancelled() => return,
        }
    }
}

/// Serves jobs until `cancel` fires.
///
/// # Errors
/// [`AgentError::Config`] when the HTTP client cannot be built. Connection failures are retried.
pub async fn connect(cfg: ConnectConfig, cancel: CancellationToken) -> Result<(), AgentError> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(40))
        .build()
        .map_err(|e| AgentError::Config(e.to_string()))?;
    let Some(token) = resolve_token(&cfg, &http, &cancel).await else {
        return Ok(());
    };
    let cfg = ConnectConfig { token, ..cfg };
    // This process's boot id: the platform ends jobs a previous process was running.
    let boot = ulid::Ulid::new().to_string().to_lowercase();
    let jobs: Jobs = Arc::new(Mutex::new(HashMap::new()));
    // The link (spec 025 / H04): commands, events, logs and metrics. Runner jobs keep their
    // own long-poll below, unchanged.
    start_trial(&cfg);
    let identity = start_identity(&cfg, &http, &cancel).await;
    let link = spawn_link(&cfg, &boot, &identity, &cancel);
    let host = cfg.probe.host();
    let mut last_beat: Option<tokio::time::Instant> = None;
    while !cancel.is_cancelled() {
        if last_beat.is_none_or(|t| t.elapsed() >= Duration::from_secs(20)) {
            let beat = http
                .post(format!("{}/v1/compute/agent/heartbeat", cfg.url))
                .bearer_auth(&cfg.token)
                .json(&info(&boot, &host))
                .send()
                .await;
            match beat {
                Ok(r) if r.status().as_u16() == 401 => {
                    tracing::error!("the platform refused this server's token; retrying in 30 s");
                    pause(&cancel, 30).await;
                    continue;
                }
                Ok(_) => last_beat = Some(tokio::time::Instant::now()),
                Err(e) => {
                    tracing::warn!(error = %e.without_url(), "heartbeat failed; retrying");
                    pause(&cancel, 5).await;
                    continue;
                }
            }
        }
        let poll = tokio::select! {
            r = http
                .get(format!("{}/v1/compute/agent/jobs?wait=20&boot={boot}", cfg.url))
                .bearer_auth(&cfg.token)
                .send() => r,
            () = cancel.cancelled() => break,
        };
        let ops = match poll {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("ops").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            Ok(r) => {
                tracing::warn!(status = %r.status(), "polling for jobs failed; retrying");
                pause(&cancel, 5).await;
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e.without_url(), "polling for jobs failed; retrying");
                pause(&cancel, 5).await;
                continue;
            }
        };
        for op in ops {
            let Some(job) = op.get("job").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            match op.get("op").and_then(Value::as_str) {
                Some("start") => start(&cfg, &http, &jobs, job, &op),
                Some("end") => {
                    let known = jobs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&job)
                        .cloned();
                    match known {
                        Some(t) => t.cancel(),
                        // Not running here (a restart, a lost report): say it has ended.
                        None => report_exit(&http, &cfg, &job, 130).await,
                    }
                }
                _ => {}
            }
        }
    }
    for t in jobs.lock().unwrap_or_else(PoisonError::into_inner).values() {
        t.cancel();
    }
    if let Some(link) = link {
        // The link says goodbye on its own when `cancel` fires; give it a moment.
        let _ = tokio::time::timeout(Duration::from_secs(5), link).await;
    }
    Ok(())
}

/// Tells the platform a job exited (retried a few times).
async fn report_exit(http: &reqwest::Client, cfg: &ConnectConfig, job: &str, code: i32) {
    for _ in 0..5 {
        let sent = http
            .post(format!("{}/v1/compute/agent/jobs/{job}", cfg.url))
            .bearer_auth(&cfg.token)
            .json(&json!({ "state": "exited", "exit_code": code }))
            .send()
            .await;
        if sent.is_ok_and(|r| r.status().is_success()) {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn pause(cancel: &CancellationToken, seconds: u64) {
    tokio::select! {
        () = tokio::time::sleep(Duration::from_secs(seconds)) => {}
        () = cancel.cancelled() => {}
    }
}

fn start(cfg: &ConnectConfig, http: &reqwest::Client, jobs: &Jobs, job: String, op: &Value) {
    let env: BTreeMap<String, String> = op
        .get("env")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let token = CancellationToken::new();
    {
        let mut map = jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(&job) {
            return;
        }
        map.insert(job.clone(), token.clone());
    }
    let (cfg, http, jobs) = (cfg.clone(), http.clone(), jobs.clone());
    tokio::spawn(async move {
        let code = if cfg.in_process {
            match AgentConfig::from_env(&env) {
                Ok(agent) => Box::pin(crate::run_until(agent, token)).await.unwrap_or(1),
                Err(e) => {
                    tracing::warn!(error = %e, "a job arrived without a usable environment");
                    1
                }
            }
        } else {
            child(&env, &token).await
        };
        report_exit(&http, &cfg, &job, code).await;
        jobs.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&job);
    });
}

/// Runs a job as `ever-one runner` with only its environment (plus what a process needs to start).
async fn child(env: &BTreeMap<String, String>, cancel: &CancellationToken) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    let mut command = tokio::process::Command::new(exe);
    // When the agent runs as root (its token lives in a root-only directory), jobs run as the
    // runner user, so job code cannot read the token or another job's environment.
    #[cfg(target_os = "linux")]
    if nix::unistd::geteuid().is_root() {
        let id = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(10001)
        };
        command
            .uid(id("ONE_AGENT_JOB_UID"))
            .gid(id("ONE_AGENT_JOB_GID"));
    }
    let spawned = command
        .arg("runner")
        .env_clear()
        .envs(env)
        .envs(
            [
                "PATH",
                "HOME",
                "USERPROFILE",
                "SYSTEMROOT",
                "TEMP",
                "TMP",
                "LANG",
            ]
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_owned(), v))),
        )
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = spawned else {
        return 1;
    };
    tokio::select! {
        status = child.wait() => status.ok().and_then(|s| s.code()).unwrap_or(1),
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            130
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{ConnectConfig, LateAsker};
    use crate::facts::FactsSource;

    /// A host whose engine the test starts and stops.
    #[derive(Clone, Default)]
    struct Host(Arc<std::sync::Mutex<Option<ever_one_node_proto::facts::Engine>>>);

    impl Host {
        fn engine(&self, running: bool) {
            *self.0.lock().unwrap() = running.then(|| ever_one_node_proto::facts::Engine {
                name: "docker".into(),
                version: "27.0.3".into(),
                ..Default::default()
            });
        }
    }

    #[async_trait::async_trait]
    impl FactsSource for Host {
        async fn facts(&self) -> ever_one_node_proto::Facts {
            ever_one_node_proto::Facts {
                engine: self.0.lock().unwrap().clone(),
                ..Default::default()
            }
        }
    }

    fn volumes() -> ever_one_node_proto::volume::VolumeFacts {
        use ever_one_node_proto::volume::{NodeDriver, VolumeFacts};

        VolumeFacts {
            drivers: vec![NodeDriver::Dir, NodeDriver::Image],
            encryption: true,
            io_limits: false,
        }
    }

    /// `host`'s link facts, with the volumes above and a build capability.
    fn linked(host: &Host, given: bool) -> Arc<dyn FactsSource> {
        let build = serde_json::json!({ "engine": "buildkit", "slots": 1, "rootless": false });
        super::link_facts(host.clone(), given, Some(volumes()), Some(build))
    }

    /// Whether `facts` report what the node builds.
    async fn builds(facts: &dyn FactsSource) -> bool {
        facts
            .facts()
            .await
            .extra
            .contains_key(ever_one_build_api::node::FACT)
    }

    /// The volumes the agent can hold stay in its facts while the engine does not answer: without
    /// them, One's node target falls back to `dir` volumes and would place new ones there without
    /// the image driver or encryption, and they would stay so.
    #[tokio::test(start_paused = true)]
    async fn the_volumes_stay_while_the_engine_does_not_answer() {
        let host = Host::default();
        let facts = linked(&host, false);
        host.engine(false);
        let volumes_now = |facts: Arc<dyn FactsSource>| async move {
            facts
                .facts()
                .await
                .extra
                .get(ever_one_node_proto::volume::FACT)
                .cloned()
        };
        let at_once = volumes_now(facts.clone()).await;
        tokio::time::advance(std::time::Duration::from_mins(1)).await;
        let later = volumes_now(facts).await;
        let reported = serde_json::to_value(volumes()).ok();
        assert_eq!(
            (at_once, later),
            (reported.clone(), reported),
            "(the volumes as the engine stops answering, a minute later)"
        );
    }

    /// What the node builds outlasts a few missed answers: One's scheduler fails a build on a
    /// workspace with no builder listed, so one slow answer must not take it away. It goes after 30
    /// s without an answer, as One's debounce of the same probe counts. An engine given to the
    /// agent in its process has no socket to read, and what it builds stays.
    #[tokio::test(start_paused = true)]
    async fn what_the_node_builds_outlasts_a_few_missed_answers() {
        use std::time::Duration;

        let host = Host::default();
        let facts = linked(&host, false);
        host.engine(true);
        let mut seen = vec![builds(facts.as_ref()).await];
        host.engine(false);
        for step in [10, 10, 9, 1] {
            seen.push(builds(facts.as_ref()).await);
            tokio::time::advance(Duration::from_secs(step)).await;
        }
        seen.push(builds(facts.as_ref()).await);
        let given = linked(&Host::default(), true);
        tokio::time::advance(Duration::from_mins(1)).await;
        seen.push(builds(given.as_ref()).await);
        assert_eq!(
            seen,
            [true, true, true, true, true, false, true],
            "(answering, then 0, 10, 20, 29 and 30 s without an answer, an engine given)"
        );
    }

    /// What the node builds comes back at the engine's first answer, and the grace starts again
    /// from it: a miss right after does not take it away.
    #[tokio::test(start_paused = true)]
    async fn what_the_node_builds_comes_back_at_the_first_answer() {
        use std::time::Duration;

        let host = Host::default();
        let facts = linked(&host, false);
        host.engine(false);
        tokio::time::advance(Duration::from_secs(30)).await;
        let gone = builds(facts.as_ref()).await;
        host.engine(true);
        let back = builds(facts.as_ref()).await;
        host.engine(false);
        tokio::time::advance(Duration::from_secs(10)).await;
        let missed_once = builds(facts.as_ref()).await;
        assert_eq!(
            (gone, back, missed_once),
            (false, true, true),
            "(30 s without an answer, the first answer, one miss 10 s later)"
        );
    }

    /// What the node builds waits for the engine's first answer: a link whose first reading finds
    /// the engine slow or still starting reports no build, rather than one no engine has backed for
    /// up to 30 s. It comes at the first answer.
    #[tokio::test(start_paused = true)]
    async fn what_the_node_builds_waits_for_the_engine_s_first_answer() {
        let host = Host::default();
        let facts = linked(&host, false);
        host.engine(false);
        let before = builds(facts.as_ref()).await;
        host.engine(true);
        let answered = builds(facts.as_ref()).await;
        assert_eq!(
            (before, answered),
            (false, true),
            "(the link's first reading, the engine silent; its first answer)"
        );
    }

    /// The agent's own wiring gates what it builds on the engine's answers (`node_facts`): only
    /// an engine given in the process is exempt, which the end-to-end tests' agents are, so they
    /// cannot see this. A node whose engine never answers reports no build once the grace has
    /// passed.
    #[tokio::test(start_paused = true)]
    async fn a_node_whose_engine_never_answers_reports_no_build() {
        let dir = std::env::temp_dir().join(format!("ever-one-connect-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = BTreeMap::new();
        for (key, value) in [
            ("ONE_AGENT_URL", "https://one.example".to_owned()),
            ("ONE_AGENT_TOKEN", "token".to_owned()),
            ("ONE_AGENT_HOST_ROOT", dir.display().to_string()),
            (
                "ONE_AGENT_ENGINE_SOCKET",
                dir.join("no-engine.sock").display().to_string(),
            ),
        ] {
            env.insert(key.to_owned(), value);
        }
        let cfg = ConnectConfig::from_env(&env).unwrap();
        let builds_here = Arc::new(crate::build::Builds::new(
            Arc::new(crate::engine::FakeEngine::default()),
            Arc::new(LateAsker::default()),
            crate::build::Layout::at(dir.join("builds")),
            crate::build::Host {
                cpus: 2,
                memory_mib: 4096,
            },
        ));
        let facts = super::node_facts(&cfg, true, Some(&builds_here));
        tokio::time::advance(std::time::Duration::from_mins(1)).await;
        let late = builds(facts.as_ref()).await;
        assert!(
            !late,
            "a node whose engine never answered still reports a build"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The asker the workloads and the builds hold does not keep the link's runtime alive (its
    /// handlers hold them in turn): once the link lets go, the runtime goes, and asking then is
    /// answered by nobody.
    #[tokio::test]
    async fn the_late_asker_keeps_no_runtime_alive() {
        let asker = Arc::new(LateAsker::default());
        let runtime = crate::link::Runtime::new(
            crate::link::Handlers::new(),
            Arc::new(crate::link::Outbox::new()),
        );
        let _ = asker.0.set(Arc::downgrade(&runtime));
        let watch = Arc::downgrade(&runtime);
        drop(runtime);
        assert!(watch.upgrade().is_none(), "the asker kept the runtime");
        let answer =
            crate::link::Asker::ask(asker.as_ref(), "secret.value", serde_json::Value::Null)
                .await
                .unwrap_err();
        assert!(
            matches!(answer, crate::link::AskError::NotAnswered(_)),
            "{answer:?}"
        );
    }

    #[test]
    fn config_needs_both_and_hides_the_token() {
        let mut env = BTreeMap::new();
        env.insert(
            "ONE_AGENT_URL".to_owned(),
            "https://one.example/".to_owned(),
        );
        assert!(ConnectConfig::from_env(&env).is_err());
        env.insert("ONE_AGENT_TOKEN".to_owned(), "secret".to_owned());
        let cfg = ConnectConfig::from_env(&env).unwrap();
        assert_eq!(cfg.url, "https://one.example");
        assert!(!format!("{cfg:?}").contains("secret"));
        env.remove("ONE_AGENT_TOKEN");
        env.insert("ONE_AGENT_ENROLL".to_owned(), "once".to_owned());
        let cfg = ConnectConfig::from_env(&env).unwrap();
        assert!(cfg.token.is_empty() && !format!("{cfg:?}").contains("once"));
    }
}
