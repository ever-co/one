//! Builds on this node (spec 032 / H11 decisions 5 and 6): the `build.*` commands.
//!
//! A build is two containers on the node's engine:
//!
//! - **`ever-buildkitd`**, the node's one build engine (the image One names, by digest; its state on
//!   the volume `ever-buildkit-state`; its socket in the run directory). It is privileged for now
//!   (rootless needs security options the engine seam does not carry yet). On a
//!   workload node (`capped`), it runs under half the node's CPUs and memory (at least 1 GiB).
//! - **`ever-build-<id>`**, the build's client (`ever-one-builder`, by digest): it reads the job
//!   from a read-only file on the host's `/run` (a tmpfs on systemd hosts: credentials and secrets
//!   never reach a disk, nor the container's environment), and talks to buildkitd over its socket.
//!   **It never sees the container engine's socket**, and runs with every capability dropped, as
//!   [`CLIENT_UID`] (the job's file is that user's, buildkitd's socket that group's), with a tmpfs
//!   of its own for credentials ([`SECRETS_DIR`]). Its entrypoint is `ever-one build-step`.
//!
//! `build.run` carries no secret (H04 decision 12): the agent asks One for the job with the
//! build's one-time lease (`build.job`), over its own link, and keeps it only in that file.
//!
//! The client reports by printing one [`BuildEvent`] as JSON per line; any other line is a log
//! line (cut at [`node::LINE_MAX`], with the job's secret values replaced by their names). The
//! agent reads the client's log every second into the build's events, which `build.events` pages
//! by cursor. It also ends builds: past the job's timeout (`TimedOut`), on `build.cancel`
//! (`Canceled`), and when the client exits without an outcome (`Failed`, the builder's fault).
//! An ended build's events are kept for an hour; its containers and job file are removed at once.
//!
//! None of this is `ever.managed`: the workload reconcile neither sees nor removes it.
//!
//! **Local mode** (decision 29, a job with `local`): the client writes the image as a tarball to
//! a folder of its own on disk ([`Layout::out`], mounted at [`OUT_DIR`]). Its success is held
//! until the agent has loaded the tarball into the engine; the outcome then names the image by
//! the id the engine gave it, and a tarball that does not load fails the build on the builder.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_build_api::node::{
    self, BuildRef, Buildkit, EventsAsk, JobAnswer, JobAsk, PruneAsk, RunBuild, Started,
};
use ever_one_build_api::{
    BuildEvent, BuildJob, EventPage, FailureReason, LogStream, Outcome, PruneReport, Sequenced,
};
use ever_one_node_proto::command::{Command, ErrorCode, Outcome as Answer};
use ever_one_node_proto::runtime::{LABEL_WORKSPACE, Limits, Restart, RuntimeSpec, Tmpfs};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::engine::{Container, ContainerSpec, Engine, EngineError, Mount};
use crate::link::{AskError, Asker, CommandHandler};

/// The node's buildkitd container.
pub const BUILDKITD: &str = "ever-buildkitd";
/// The prefix of a build's client container (`ever-build-<id>`).
pub const CLIENT: &str = "ever-build-";
/// The label on every build container: `buildkitd`, or the build id.
pub const LABEL: &str = "ever.build";
/// The label saying whether buildkitd runs capped (`true`, `false`).
pub const LABEL_CAPPED: &str = "ever.build.capped";
/// The label carrying a client's deadline (seconds since the epoch), for a restarted agent.
pub const LABEL_DEADLINE: &str = "ever.build.deadline";
/// buildkitd's label: which registries' certificate authorities its configuration trusts (a
/// digest of them; absent when it trusts none).
pub const LABEL_CAS: &str = "ever.build.cas";
/// Where buildkitd's configuration appears in its container.
pub const CONFIG_DIR: &str = "/etc/buildkit";
/// The network build containers join (the engine's default bridge takes no aliases).
pub const NETWORK: &str = "ever-builds";
/// The volume buildkitd keeps its state and cache on.
pub const STATE_VOLUME: &str = "ever-buildkit-state";
/// Where buildkitd's socket directory appears in both containers.
pub const SOCKET_DIR: &str = "/run/buildkit";
/// Where the job's directory appears in the client.
pub const JOB_DIR: &str = "/run/ever/build";
/// The job's file name in it.
pub const JOB_FILE: &str = "job.json";
/// The client's environment: the job file's path.
pub const ENV_JOB: &str = "EVER_BUILD_JOB";
/// The client's environment: buildkitd's address (`buildctl`'s own variable).
pub const ENV_BUILDKIT: &str = "BUILDKIT_HOST";
/// The client's environment: where a local-mode build writes its image tarball.
pub const ENV_OUT: &str = "EVER_BUILD_OUT";
/// Where the local-mode output folder appears in the client.
pub const OUT_DIR: &str = "/run/ever/out";
/// The image tarball a local-mode build writes there.
pub const IMAGE_TAR: &str = "image.tar";
/// buildkitd keeps this much cache (MB) before its garbage collection frees some (decision 17).
pub const CACHE_KEEP_MB: u64 = 20_000;
/// The user and group the client runs as (`one` in One's images): the job's file and folder are
/// theirs, and buildkitd's socket is their group's.
pub const CLIENT_UID: u32 = 10_001;
/// Where the client keeps credentials (its registry login, a Git key): a tmpfs of its own.
pub const SECRETS_DIR: &str = "/run/ever/secrets";
/// The size of [`SECRETS_DIR`], in MiB.
const SECRETS_MIB: u32 = 16;
/// How long an ended build's events stay readable.
pub const KEEP_ENDED: Duration = Duration::from_hours(1);
/// The most builds at once on any node.
const SLOTS_MAX: u32 = 8;
/// How long a client gets to stop before it is killed.
const GRACE_S: u32 = 10;
/// The longest a prune may run.
const PRUNE_TIMEOUT: Duration = Duration::from_mins(10);

/// Where the build files are, as the agent sees them and as the engine mounts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The run directory as the agent sees it.
    pub dir: PathBuf,
    /// What the engine mounts as the run directory (the same path on a host).
    pub source: String,
    /// Where local-mode builds leave their image tarballs, on disk (a tarball may be large).
    pub out: PathBuf,
}

impl Layout {
    /// A node's layout: `/run/ever-one/build` (a tmpfs on systemd hosts), and local-mode
    /// tarballs under `/var/lib/ever-one/build-out`.
    #[must_use]
    pub fn on_node() -> Self {
        Self {
            out: PathBuf::from("/var/lib/ever-one/build-out"),
            ..Self::at("/run/ever-one/build")
        }
    }

    /// A layout at `dir`, mounted from the same path; tarballs under `dir/out`.
    #[must_use]
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let source = dir.to_string_lossy().replace('\\', "/");
        let out = dir.join("out");
        Self { dir, source, out }
    }

    fn out_dir(&self, build: &str) -> PathBuf {
        self.out.join(build)
    }

    fn out_source(&self, build: &str) -> String {
        self.out_dir(build).to_string_lossy().replace('\\', "/")
    }

    fn job_dir(&self, build: &str) -> PathBuf {
        self.dir.join("jobs").join(build)
    }

    fn socket_dir(&self) -> PathBuf {
        self.dir.join("buildkit")
    }

    /// buildkitd's configuration: `buildkitd.toml`, the certificate authorities it names, and
    /// `cas.json` (every registry's, by host).
    fn config_dir(&self) -> PathBuf {
        self.dir.join("buildkit-config")
    }
}

/// The certificate authorities buildkitd's configuration holds now, by registry host.
fn written_cas(layout: &Layout) -> BTreeMap<String, String> {
    std::fs::read(layout.config_dir().join("cas.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// [`LABEL_CAS`] for `cas`: the first 16 hex digits of the SHA-256 of their JSON; `None` for none.
fn cas_label(cas: &BTreeMap<String, String>) -> Option<String> {
    if cas.is_empty() {
        return None;
    }
    let json = serde_json::to_vec(cas).unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, &json);
    Some(
        digest
            .as_ref()
            .iter()
            .take(8)
            .fold(String::with_capacity(16), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            }),
    )
}

/// The folder of a registry host's certificate authority (`host:5000` becomes `host_5000`).
fn ca_folder(host: &str) -> String {
    host.replace(':', "_")
}

/// Writes buildkitd's configuration trusting `cas` (hosts already checked by the job).
fn write_config(layout: &Layout, cas: &BTreeMap<String, String>) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let dir = layout.config_dir();
    let _ = std::fs::remove_dir_all(dir.join("certs"));
    let mut toml = String::from(
        "# Written by the Ever One agent: the registries' certificate authorities (spec 032 decision 16).\n",
    );
    for (host, pem) in cas {
        let folder = dir.join("certs").join(ca_folder(host));
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join("ca.pem"), pem)?;
        let _ = write!(
            toml,
            "\n[registry.\"{host}\"]\n  ca = [\"{CONFIG_DIR}/certs/{}/ca.pem\"]\n",
            ca_folder(host)
        );
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("buildkitd.toml"), toml)?;
    std::fs::write(
        dir.join("cas.json"),
        serde_json::to_vec(cas).map_err(std::io::Error::other)?,
    )
}

/// What the node has: the slots and caps follow from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    /// CPUs.
    pub cpus: u32,
    /// Memory (MiB).
    pub memory_mib: u64,
}

impl Host {
    /// Builds at once (decision 4): half the CPUs, at least one, at most eight.
    #[must_use]
    pub fn slots(self) -> u32 {
        (self.cpus / 2).clamp(1, SLOTS_MAX)
    }

    /// buildkitd's limits on a workload node (decision 2): half the CPUs and memory, at least
    /// 1 GiB.
    #[must_use]
    pub fn capped(self) -> Limits {
        Limits {
            cpu_millis: self.cpus.max(1) * 500,
            memory_mib: u32::try_from((self.memory_mib / 2).max(1024)).unwrap_or(u32::MAX),
            ..Limits::default()
        }
    }

    /// The node's build capability, as its facts report it (`Facts::extra["build"]`).
    #[must_use]
    pub fn fact(self) -> Value {
        json!({
            "engine": "buildkit",
            "slots": self.slots(),
            "rootless": false,
            "cache_gib": CACHE_KEEP_MB / 1000,
        })
    }
}

/// The node's facts with its build capability (`Facts::extra["build"]`) when it builds: what
/// the `compute` plugin turns into the target capability `build`.
#[derive(Debug, Clone)]
pub struct WithBuild<F> {
    facts: F,
    build: Option<Value>,
}

impl<F> WithBuild<F> {
    /// `facts`, plus `build` when the node builds.
    #[must_use]
    pub const fn new(facts: F, build: Option<Value>) -> Self {
        Self { facts, build }
    }
}

#[async_trait]
impl<F: crate::facts::FactsSource> crate::facts::FactsSource for WithBuild<F> {
    async fn facts(&self) -> ever_one_node_proto::Facts {
        let mut facts = self.facts.facts().await;
        if let Some(build) = &self.build {
            facts.extra.insert(node::FACT.to_owned(), build.clone());
        }
        facts
    }
}

/// Why a command was refused: the node protocol's code and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The error code ([`ErrorCode`]'s names).
    pub code: &'static str,
    /// For a person.
    pub message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn engine(e: &EngineError) -> Self {
        let code = match e {
            EngineError::Unreachable(_) => ErrorCode::BUSY,
            _ => ErrorCode::FAILED,
        };
        Self::new(code, e.to_string())
    }

    fn answer(self) -> Answer {
        Answer::error(self.code, self.message)
    }
}

/// Where the reading of a client's log stands: the last line's time and how many lines at that
/// time were read (the engine's `since` is in whole seconds).
#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    at_ns: u64,
    seen: usize,
}

#[derive(Debug, Default)]
struct Kept {
    events: Vec<BuildEvent>,
    finished: Option<Outcome>,
    ended: Option<Instant>,
    cursor: Cursor,
}

/// One build on this node.
#[derive(Debug)]
struct Run {
    id: String,
    container: String,
    /// The job's secrets, `(name, value)`, replaced in log lines.
    secrets: Vec<(String, String)>,
    deadline: Instant,
    cancel: CancellationToken,
    kept: Mutex<Kept>,
    /// Local mode: the reference the image tarball holds (`ever.local/…:<build id>`).
    local: Option<String>,
    /// Local mode: the client's outcome, held until the image is in the engine.
    held: Mutex<Option<Outcome>>,
}

impl Run {
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn redact(&self, line: &str) -> String {
        self.secrets
            .iter()
            .filter(|(_, value)| value.len() >= 4)
            .fold(line.to_owned(), |l, (name, value)| {
                l.replace(value.as_str(), &format!("[secret {name}]"))
            })
    }

    /// Keeps `event` unless the build has ended; a `Finished` ends it.
    fn push(&self, event: BuildEvent) {
        let mut k = self.kept();
        if k.finished.is_some() {
            return;
        }
        if let BuildEvent::Finished { outcome } = &event {
            k.finished = Some(outcome.clone());
            k.ended = Some(Instant::now());
        }
        k.events.push(event);
    }

    /// Ends the build with `outcome` unless it has ended already.
    fn end(&self, outcome: Outcome) {
        self.push(BuildEvent::Finished { outcome });
    }

    fn ended(&self) -> bool {
        self.kept().finished.is_some()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<Outcome>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The node's builds.
pub struct Builds {
    engine: Arc<dyn Engine>,
    asker: Arc<dyn Asker>,
    layout: Layout,
    host: Host,
    poll: Duration,
    runs: Mutex<BTreeMap<String, Arc<Run>>>,
    /// The layout's directory when it is a scratch directory of these builds' own (an agent
    /// inside another process): removed when they go.
    scratch: Option<crate::scratch::ScratchDir>,
}

impl std::fmt::Debug for Builds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builds")
            .field("layout", &self.layout)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Builds {
    /// The builds of a node with `host`'s room, on `engine`, with files under `layout`; jobs are
    /// asked of One through `asker`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, asker: Arc<dyn Asker>, layout: Layout, host: Host) -> Self {
        Self {
            engine,
            asker,
            layout,
            host,
            poll: Duration::from_secs(1),
            runs: Mutex::new(BTreeMap::new()),
            scratch: None,
        }
    }

    /// The same builds with their files under a scratch directory of their own (an agent inside
    /// another process, tests), removed with everything in it when they go.
    #[must_use]
    pub fn with_scratch_layout(mut self) -> Self {
        let dir = crate::scratch::ScratchDir::new("ever-one-build");
        self.layout = Layout::at(dir.path());
        self.scratch = Some(dir);
        self
    }

    /// The same builds, reading clients' logs every `poll` (tests).
    #[must_use]
    pub const fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    /// The node's build capability fact.
    #[must_use]
    pub fn fact(&self) -> Value {
        self.host.fact()
    }

    fn runs(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<Run>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run_of(&self, build: &str) -> Option<Arc<Run>> {
        self.runs().get(build).cloned()
    }

    /// Forgets builds that ended more than [`KEEP_ENDED`] ago.
    fn evict(&self) {
        self.runs()
            .retain(|_, run| run.kept().ended.is_none_or(|at| at.elapsed() < KEEP_ENDED));
    }

    fn active(&self) -> usize {
        self.runs().values().filter(|r| !r.ended()).count()
    }

    /// `build.run`: starts the build once: asks One for its job, then starts its client.
    ///
    /// # Errors
    /// `invalid` for a job or images the node does not run; `busy` with every slot taken or the
    /// engine away; `failed` when the engine refuses or One does not hand the job.
    pub async fn run(self: &Arc<Self>, ask: RunBuild) -> Result<Started, Refusal> {
        self.evict();
        let id = ask.build_id.clone();
        check(&ask)?;
        if self.run_of(&id).is_some() || self.adopt(&id).await?.is_some() {
            return Ok(Started {
                build_id: id,
                replay: true,
            });
        }
        let slots = self.host.slots() as usize;
        if self.active() >= slots {
            return Err(Refusal::new(
                ErrorCode::BUSY,
                format!("every build slot of this node ({slots}) is taken"),
            ));
        }
        let job = self.job(&ask).await?;
        self.buildkitd(&ask.buildkit, ask.capped, &job.registry_cas)
            .await?;
        let run = self.client(&ask, &job).await?;
        self.runs().insert(id.clone(), run.clone());
        tokio::spawn(self.clone().pump(run));
        Ok(Started {
            build_id: id,
            replay: false,
        })
    }

    /// `build.events`: the build's events after `ask.after`.
    ///
    /// # Errors
    /// `not_found` for a build this node does not know.
    pub async fn events(self: &Arc<Self>, ask: &EventsAsk) -> Result<EventPage, Refusal> {
        self.evict();
        let run = match self.run_of(&ask.build_id) {
            Some(run) => run,
            None => self.adopt(&ask.build_id).await?.ok_or_else(|| {
                Refusal::new(
                    ErrorCode::NOT_FOUND,
                    format!("this node has no build {}", ask.build_id),
                )
            })?,
        };
        Ok(page(&run.kept(), ask.after))
    }

    /// `build.cancel`: stops the build; an ended or unknown build changes nothing.
    ///
    /// # Errors
    /// None today; the signature leaves room for the engine's.
    pub async fn cancel(self: &Arc<Self>, build: &str) -> Result<(), Refusal> {
        let run = match self.run_of(build) {
            Some(run) => Some(run),
            None => self.adopt(build).await?,
        };
        if let Some(run) = run {
            run.cancel.cancel();
        }
        Ok(())
    }

    /// A build's client container left by an agent that restarted: its events are read again
    /// from the start of its log.
    async fn adopt(self: &Arc<Self>, build: &str) -> Result<Option<Arc<Run>>, Refusal> {
        if !node_safe(build) {
            return Ok(None);
        }
        let name = format!("{CLIENT}{build}");
        let containers = self
            .engine
            .containers()
            .await
            .map_err(|e| Refusal::engine(&e))?;
        let Some(found) = containers.into_iter().find(|c| c.name == name) else {
            return Ok(None);
        };
        let left = found
            .labels
            .get(LABEL_DEADLINE)
            .and_then(|d| d.parse::<u64>().ok())
            .map_or(Duration::ZERO, |d| {
                Duration::from_secs(d.saturating_sub(epoch_s()))
            });
        // The job file is still there: its secrets, and whether its image is a local one.
        let job = std::fs::read(self.layout.job_dir(build).join(JOB_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<BuildJob>(&b).ok());
        let run = Arc::new(Run {
            id: build.to_owned(),
            container: name,
            secrets: job.as_ref().map(secrets_of).unwrap_or_default(),
            deadline: Instant::now() + left,
            cancel: CancellationToken::new(),
            kept: Mutex::new(Kept::default()),
            local: job
                .as_ref()
                .and_then(|j| j.local.as_ref().map(|l| l.reference(build))),
            held: Mutex::new(None),
        });
        let mut runs = self.runs();
        if let Some(other) = runs.get(build) {
            return Ok(Some(other.clone()));
        }
        runs.insert(build.to_owned(), run.clone());
        drop(runs);
        tokio::spawn(self.clone().pump(run.clone()));
        Ok(Some(run))
    }

    /// The build network, then buildkitd with `kit`'s image and the cap asked for. A buildkitd
    /// of another image or cap is replaced while no build uses it; while builds do, it serves
    /// this one too.
    /// The node's buildkitd, running `kit` and trusting the certificate authorities it trusted
    /// already and `more` (decision 16): replaced while no build runs when it differs. While builds
    /// run it stays as it is, and a build that needs a certificate authority it does not trust
    /// yet is refused `busy`, to start once they end.
    async fn buildkitd(
        &self,
        kit: &Buildkit,
        capped: bool,
        more: &BTreeMap<String, String>,
    ) -> Result<(), Refusal> {
        self.network().await?;
        let engine = &self.engine;
        let found = engine
            .containers()
            .await
            .map_err(|e| Refusal::engine(&e))?
            .into_iter()
            .find(|c| c.name == BUILDKITD);
        let before = written_cas(&self.layout);
        let mut cas = before.clone();
        cas.extend(more.iter().map(|(h, p)| (h.clone(), p.clone())));
        let label = cas_label(&cas);
        if let Some(c) = &found {
            let trusted = c.labels.get(LABEL_CAS).cloned();
            let same = c.image == kit.image
                && c.labels.get(LABEL_CAPPED).map(String::as_str) == Some(bool_str(capped))
                && trusted == label;
            // The running buildkitd trusts `before` when its label says so.
            let covered = more.is_empty()
                || (trusted == cas_label(&before)
                    && more.iter().all(|(h, p)| before.get(h) == Some(p)));
            if c.state == "running" && same {
                return Ok(());
            }
            if c.state == "running" && self.active() > 0 {
                if covered {
                    return Ok(());
                }
                return Err(Refusal::new(
                    ErrorCode::BUSY,
                    "BuildKit trusts this registry's certificate authority once the builds it runs end",
                ));
            }
            if same && engine.start(&c.id).await.is_ok() {
                return Ok(());
            }
            let _ = engine.stop(&c.id, GRACE_S).await;
            engine
                .remove(&c.id)
                .await
                .map_err(|e| Refusal::engine(&e))?;
        }
        std::fs::create_dir_all(self.layout.socket_dir()).map_err(|e| {
            Refusal::new(
                ErrorCode::FAILED,
                format!("the build socket directory: {e}"),
            )
        })?;
        if label.is_some() {
            write_config(&self.layout, &cas).map_err(|e| {
                Refusal::new(
                    ErrorCode::FAILED,
                    format!("BuildKit's configuration could not be written: {e}"),
                )
            })?;
        }
        engine
            .pull(&kit.image)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        let spec = buildkitd_spec(&self.layout, kit, capped.then(|| self.host.capped()), label);
        let id = engine
            .create(&spec)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        engine.start(&id).await.map_err(|e| Refusal::engine(&e))
    }

    async fn network(&self) -> Result<(), Refusal> {
        let networks = self
            .engine
            .networks()
            .await
            .map_err(|e| Refusal::engine(&e))?;
        if networks.iter().any(|n| n.name == NETWORK) {
            return Ok(());
        }
        let labels = BTreeMap::from([(LABEL.to_owned(), "network".to_owned())]);
        match self.engine.create_network(NETWORK, &labels, false).await {
            Ok(_) => Ok(()),
            // Made between the look and the create: there now.
            Err(EngineError::Refused(m)) if m.contains("exists") => Ok(()),
            Err(e) => Err(Refusal::engine(&e)),
        }
    }

    /// The build's job, asked of One with the build's lease.
    async fn job(&self, ask: &RunBuild) -> Result<BuildJob, Refusal> {
        let payload = serde_json::to_value(JobAsk {
            build_id: ask.build_id.clone(),
            lease: ask.lease.clone(),
        })
        .map_err(|e| Refusal::new(ErrorCode::FAILED, e.to_string()))?;
        let answer = self
            .asker
            .ask(node::JOB, payload)
            .await
            .map_err(|e| match e {
                AskError::NotAnswered(_) => Refusal::new(
                    ErrorCode::UNSUPPORTED,
                    "this One does not hand build jobs to nodes",
                ),
                AskError::Timeout => {
                    Refusal::new(ErrorCode::BUSY, "One did not hand the build's job in time")
                }
                other @ AskError::Refused { .. } => {
                    Refusal::new(ErrorCode::FAILED, format!("the build's job: {other}"))
                }
            })?;
        let JobAnswer { job } = serde_json::from_value(answer)
            .map_err(|e| Refusal::new(ErrorCode::FAILED, format!("the build's job: {e}")))?;
        if job.build_id != ask.build_id {
            return Err(Refusal::new(
                ErrorCode::INVALID,
                "One handed another build's job",
            ));
        }
        job.validate()
            .map_err(|e| Refusal::new(ErrorCode::INVALID, e.0))?;
        Ok(job)
    }

    /// Writes the job file and starts the client.
    async fn client(&self, ask: &RunBuild, job: &BuildJob) -> Result<Arc<Run>, Refusal> {
        let id = &ask.build_id;
        let dir = self.layout.job_dir(id);
        write_job(&dir, job).map_err(|e| {
            Refusal::new(
                ErrorCode::FAILED,
                format!("the job file could not be written: {e}"),
            )
        })?;
        let timeout = Duration::from_secs(u64::from(ask.timeout_secs.max(1)));
        let deadline_s = epoch_s() + timeout.as_secs();
        let spec = client_spec(&self.layout, ask, deadline_s);
        // Every client mounts its output folder; only a local-mode build writes there.
        prepare_out(&self.layout.out_dir(id)).map_err(|e| {
            Refusal::new(
                ErrorCode::FAILED,
                format!("the build's output folder could not be made: {e}"),
            )
        })?;
        let started = async {
            self.engine.pull(&ask.client_image).await?;
            let cid = self.engine.create(&spec).await?;
            self.engine.start(&cid).await
        }
        .await;
        if let Err(e) = started {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(Refusal::engine(&e));
        }
        Ok(Arc::new(Run {
            id: id.clone(),
            container: spec.name,
            secrets: secrets_of(job),
            deadline: Instant::now() + timeout,
            cancel: CancellationToken::new(),
            kept: Mutex::new(Kept::default()),
            local: job.local.as_ref().map(|l| l.reference(id)),
            held: Mutex::new(None),
        }))
    }

    /// Reads the client's log into the build's events until the build ends, then removes its
    /// container and job file.
    async fn pump(self: Arc<Self>, run: Arc<Run>) {
        let ended = loop {
            tokio::select! {
                () = tokio::time::sleep(self.poll) => {}
                () = run.cancel.cancelled() => {
                    self.stop(&run).await;
                    break Outcome::Canceled;
                }
            }
            self.read(&run).await;
            match self.client_state(&run).await {
                Some(c) if c.state == "running" || c.state == "created" => {}
                Some(c) => {
                    self.read(&run).await;
                    let held = run.held().take();
                    break match held {
                        Some(outcome) => self.load_local(&run, outcome).await,
                        None => unfinished(c.exit_code),
                    };
                }
                None => {
                    break Outcome::Failed {
                        reason: FailureReason::Builder,
                        message: "the build's client container is gone".into(),
                    };
                }
            }
            if Instant::now() >= run.deadline {
                self.stop(&run).await;
                break Outcome::TimedOut;
            }
        };
        run.end(ended);
        if let Some(c) = self.client_state(&run).await {
            let _ = self.engine.remove(&c.id).await;
        }
        let _ = std::fs::remove_dir_all(self.layout.job_dir(&run.id));
        let _ = std::fs::remove_dir_all(self.layout.out_dir(&run.id));
    }

    /// Local mode: loads the client's image tarball into the engine and names the outcome's
    /// images by the engine's id; a failed build passes as it is.
    async fn load_local(&self, run: &Run, outcome: Outcome) -> Outcome {
        let (Outcome::Succeeded { mut images }, Some(reference)) = (outcome.clone(), &run.local)
        else {
            return outcome;
        };
        let tar = self.layout.out_dir(&run.id).join(IMAGE_TAR);
        let loaded = self
            .engine
            .load_image(&tar, reference)
            .await
            .map_err(|e| e.to_string())
            .and_then(|id| {
                id.parse::<ever_one_image_registry_api::Digest>()
                    .map_err(|e| e.to_string())
            });
        match loaded {
            Ok(digest) => {
                for image in &mut images {
                    image.digest = digest.clone();
                }
                Outcome::Succeeded { images }
            }
            Err(why) => Outcome::Failed {
                reason: FailureReason::Builder,
                message: format!("the image could not be loaded into the engine: {why}"),
            },
        }
    }

    async fn client_state(&self, run: &Run) -> Option<Container> {
        self.engine
            .containers()
            .await
            .ok()?
            .into_iter()
            .find(|c| c.name == run.container)
    }

    async fn stop(&self, run: &Run) {
        if let Some(c) = self.client_state(run).await {
            let _ = self.engine.stop(&c.id, GRACE_S).await;
            self.read(run).await;
        }
    }

    /// The client's new log lines, as events.
    async fn read(&self, run: &Run) {
        let Some(c) = self.client_state(run).await else {
            return;
        };
        let cursor = run.kept().cursor;
        let Ok(lines) = self
            .engine
            .logs(&c.id, Some(cursor.at_ns / 1_000_000_000), None)
            .await
        else {
            return;
        };
        let mut next = cursor;
        let mut skip = cursor.seen;
        for line in lines {
            if line.at_ns < cursor.at_ns {
                continue;
            }
            if line.at_ns == cursor.at_ns && skip > 0 {
                skip -= 1;
                continue;
            }
            if line.at_ns == next.at_ns {
                next.seen += 1;
            } else {
                next = Cursor {
                    at_ns: line.at_ns,
                    seen: 1,
                };
            }
            let stream = if line.stderr {
                LogStream::Stderr
            } else {
                LogStream::Stdout
            };
            let event = match node::client_line(&line.text, stream) {
                BuildEvent::Log { stream, line } => BuildEvent::Log {
                    stream,
                    line: run.redact(&line),
                },
                other => other,
            };
            // Local mode: the outcome waits until the image is in the engine.
            if let (Some(_), BuildEvent::Finished { outcome }) = (&run.local, &event) {
                *run.held() = Some(outcome.clone());
                continue;
            }
            run.push(event);
        }
        run.kept().cursor = next;
    }

    /// `build.prune`: runs the client's prune against buildkitd and reads what it freed.
    ///
    /// # Errors
    /// `invalid` for images not by digest; `busy` while builds run; `failed` when the engine or
    /// the prune fails.
    pub async fn prune(&self, ask: &PruneAsk) -> Result<PruneReport, Refusal> {
        if !node::pinned(&ask.client_image) || !node::pinned(&ask.buildkit.image) {
            return Err(Refusal::new(
                ErrorCode::INVALID,
                "the client and buildkit images must be pinned by digest",
            ));
        }
        if self.active() > 0 {
            return Err(Refusal::new(
                ErrorCode::BUSY,
                "builds are running on this node: prune later",
            ));
        }
        self.buildkitd(&ask.buildkit, false, &BTreeMap::new())
            .await?;
        let spec = prune_spec(&self.layout, ask);
        let engine = &self.engine;
        engine
            .pull(&ask.client_image)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        let id = engine
            .create(&spec)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        let outcome = self.prune_wait(&id).await;
        let _ = engine.stop(&id, GRACE_S).await;
        let _ = engine.remove(&id).await;
        outcome
    }

    async fn prune_wait(&self, id: &str) -> Result<PruneReport, Refusal> {
        self.engine
            .start(id)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        let deadline = Instant::now() + PRUNE_TIMEOUT;
        loop {
            tokio::time::sleep(self.poll).await;
            let state = self
                .engine
                .containers()
                .await
                .map_err(|e| Refusal::engine(&e))?
                .into_iter()
                .find(|c| c.id == id);
            match state {
                Some(c) if c.state == "running" || c.state == "created" => {}
                Some(c) if c.exit_code == Some(0) => break,
                Some(c) => {
                    return Err(Refusal::new(
                        ErrorCode::FAILED,
                        format!(
                            "the prune ended with exit code {}",
                            c.exit_code.unwrap_or(-1)
                        ),
                    ));
                }
                None => return Err(Refusal::new(ErrorCode::FAILED, "the prune is gone")),
            }
            if Instant::now() >= deadline {
                return Err(Refusal::new(ErrorCode::FAILED, "the prune ran too long"));
            }
        }
        let lines = self
            .engine
            .logs(id, None, None)
            .await
            .map_err(|e| Refusal::engine(&e))?;
        Ok(lines
            .iter()
            .rev()
            .find_map(|l| serde_json::from_str::<PruneReport>(&l.text).ok())
            .unwrap_or_default())
    }
}

/// The checks of a `build.run` before anything starts.
fn check(ask: &RunBuild) -> Result<(), Refusal> {
    if !node_safe(&ask.build_id) {
        return Err(Refusal::new(
            ErrorCode::INVALID,
            "a build id is 1 to 64 letters, digits and `_`",
        ));
    }
    if !node::pinned(&ask.client_image) || !node::pinned(&ask.buildkit.image) {
        return Err(Refusal::new(
            ErrorCode::INVALID,
            "the client and buildkit images must be pinned by digest",
        ));
    }
    let max = ever_one_build_api::job::MAX_TIMEOUT_SECS;
    if ask.timeout_secs == 0 || ask.timeout_secs > max {
        return Err(Refusal::new(
            ErrorCode::INVALID,
            format!("a build's timeout is 1 to {max} seconds"),
        ));
    }
    Ok(())
}

/// Whether `build` can name a container and a directory.
fn node_safe(build: &str) -> bool {
    (1..=64).contains(&build.len())
        && build
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn bool_str(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

fn epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn secrets_of(job: &BuildJob) -> Vec<(String, String)> {
    job.secrets
        .iter()
        .map(|(name, value)| (name.clone(), value.expose().to_owned()))
        .collect()
}

/// How a client that exited without an outcome ended.
fn unfinished(exit_code: Option<i64>) -> Outcome {
    Outcome::Failed {
        reason: FailureReason::Builder,
        message: format!(
            "the build step ended (exit code {}) without an outcome",
            exit_code.map_or_else(|| "unknown".to_owned(), |c| c.to_string())
        ),
    }
}

/// The events of `kept` after `after`: at most [`node::PAGE_EVENTS`] and about
/// [`node::PAGE_BYTES`] of log text; the outcome once the page reaches the end.
fn page(kept: &Kept, after: u64) -> EventPage {
    let start = usize::try_from(after).unwrap_or(usize::MAX);
    let mut events = Vec::new();
    let mut bytes = 0;
    for (i, event) in kept.events.iter().enumerate().skip(start) {
        if events.len() >= node::PAGE_EVENTS || bytes >= node::PAGE_BYTES {
            break;
        }
        if let BuildEvent::Log { line, .. } = event {
            bytes += line.len();
        }
        events.push(Sequenced {
            seq: u64::try_from(i + 1).unwrap_or(u64::MAX),
            event: event.clone(),
        });
    }
    let next = events.last().map_or(after, |e| e.seq);
    let at_end = usize::try_from(next).is_ok_and(|n| n >= kept.events.len());
    EventPage {
        events,
        next,
        finished: kept.finished.clone().filter(|_| at_end),
    }
}

/// The job file: a directory only the agent reads (0700), a file only it reads (0600).
fn write_job(dir: &std::path::Path, job: &BuildJob) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(job).map_err(std::io::Error::other)?;
    let path = dir.join(JOB_FILE);
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(&bytes)?;
        // The client runs as `CLIENT_UID`; an agent that is not root keeps the files its own,
        // and runs its builds as itself.
        for at in [dir, path.as_path()] {
            if let Err(e) = std::os::unix::fs::chown(at, Some(CLIENT_UID), Some(CLIENT_UID)) {
                tracing::debug!(error = %e, "the build's job stays the agent's");
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, bytes)
    }
}

fn buildkitd_spec(
    layout: &Layout,
    kit: &Buildkit,
    cap: Option<Limits>,
    cas: Option<String>,
) -> ContainerSpec {
    let mut spec = ContainerSpec {
        name: BUILDKITD.into(),
        image: kit.image.clone(),
        entrypoint: Vec::new(),
        args: vec![
            "--addr".into(),
            format!("unix://{SOCKET_DIR}/buildkitd.sock"),
            // The socket is the client's group's (0660): a client is not root.
            "--group".into(),
            CLIENT_UID.to_string(),
            format!("--oci-worker-gc-keepstorage={CACHE_KEEP_MB}"),
        ],
        env: BTreeMap::new(),
        labels: BTreeMap::from([
            (LABEL.to_owned(), "buildkitd".to_owned()),
            (LABEL_CAPPED.to_owned(), bool_str(cap.is_some()).to_owned()),
        ]),
        network: NETWORK.into(),
        alias: "buildkitd".into(),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: None,
        limits: cap.unwrap_or_default(),
        restart: Restart::Always,
        runtime: RuntimeSpec {
            privileged: true,
            ..RuntimeSpec::default()
        },
        throttles: Vec::new(),
        mounts: vec![
            Mount {
                source: STATE_VOLUME.into(),
                target: "/var/lib/buildkit".into(),
                read_only: false,
            },
            Mount {
                source: format!("{}/buildkit", layout.source),
                target: SOCKET_DIR.into(),
                read_only: false,
            },
        ],
    };
    if let Some(cas) = cas {
        spec.args
            .extend(["--config".into(), format!("{CONFIG_DIR}/buildkitd.toml")]);
        spec.labels.insert(LABEL_CAS.to_owned(), cas);
        spec.mounts.push(Mount {
            source: format!("{}/buildkit-config", layout.source),
            target: CONFIG_DIR.into(),
            read_only: true,
        });
    }
    spec
}

/// `uid:gid` of the client.
fn client_user() -> String {
    format!("{CLIENT_UID}:{CLIENT_UID}")
}

fn client_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        (ENV_JOB.to_owned(), format!("{JOB_DIR}/{JOB_FILE}")),
        (
            ENV_BUILDKIT.to_owned(),
            format!("unix://{SOCKET_DIR}/buildkitd.sock"),
        ),
        (ENV_OUT.to_owned(), OUT_DIR.to_owned()),
    ])
}

/// A local-mode build's output folder, the client's (it writes the tarball there).
fn prepare_out(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        if let Err(e) = std::os::unix::fs::chown(dir, Some(CLIENT_UID), Some(CLIENT_UID)) {
            tracing::debug!(error = %e, "the build's output folder stays the agent's");
        }
    }
    Ok(())
}

fn client_spec(layout: &Layout, ask: &RunBuild, deadline_s: u64) -> ContainerSpec {
    let id = &ask.build_id;
    ContainerSpec {
        name: format!("{CLIENT}{id}"),
        image: ask.client_image.clone(),
        entrypoint: Vec::new(),
        args: vec!["build-step".into()],
        env: client_env(),
        labels: BTreeMap::from([
            (LABEL.to_owned(), id.clone()),
            (LABEL_DEADLINE.to_owned(), deadline_s.to_string()),
            (LABEL_WORKSPACE.to_owned(), ask.workspace.to_string()),
        ]),
        network: NETWORK.into(),
        alias: format!("{CLIENT}{id}"),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: Some(client_user()),
        limits: Limits::default(),
        restart: Restart::Never,
        runtime: RuntimeSpec {
            tmpfs: vec![Tmpfs {
                path: SECRETS_DIR.into(),
                size_mib: SECRETS_MIB,
                ..Tmpfs::default()
            }],
            ..RuntimeSpec::default()
        },
        throttles: Vec::new(),
        mounts: vec![
            Mount {
                source: format!("{}/buildkit", layout.source),
                target: SOCKET_DIR.into(),
                read_only: false,
            },
            Mount {
                source: format!("{}/jobs/{id}", layout.source),
                target: JOB_DIR.into(),
                read_only: true,
            },
            Mount {
                source: layout.out_source(id),
                target: OUT_DIR.into(),
                read_only: false,
            },
        ],
    }
}

fn prune_spec(layout: &Layout, ask: &PruneAsk) -> ContainerSpec {
    let name = format!(
        "{CLIENT}prune-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let scope = serde_json::to_string(&ask.scope).unwrap_or_else(|_| "{}".into());
    ContainerSpec {
        name: name.clone(),
        image: ask.client_image.clone(),
        entrypoint: Vec::new(),
        args: vec!["build-step".into(), "prune".into(), scope],
        env: client_env(),
        labels: BTreeMap::from([(LABEL.to_owned(), "prune".to_owned())]),
        network: NETWORK.into(),
        alias: name,
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: Some(client_user()),
        limits: Limits::default(),
        restart: Restart::Never,
        runtime: RuntimeSpec::default(),
        throttles: Vec::new(),
        mounts: vec![Mount {
            source: format!("{}/buildkit", layout.source),
            target: SOCKET_DIR.into(),
            read_only: false,
        }],
    }
}

/// `build.run`: payload [`RunBuild`], answer [`Started`].
pub struct BuildRun(pub Arc<Builds>);

#[async_trait]
impl CommandHandler for BuildRun {
    async fn handle(&self, command: &Command) -> Answer {
        let Ok(ask) = serde_json::from_value::<RunBuild>(command.payload.clone()) else {
            return Answer::error(ErrorCode::INVALID, "the payload is a build to run");
        };
        match self.0.run(ask).await {
            Ok(started) => ok(&started),
            Err(refusal) => refusal.answer(),
        }
    }
}

/// `build.events`: payload [`EventsAsk`], answer [`EventPage`].
pub struct BuildEvents(pub Arc<Builds>);

#[async_trait]
impl CommandHandler for BuildEvents {
    async fn handle(&self, command: &Command) -> Answer {
        let Ok(ask) = serde_json::from_value::<EventsAsk>(command.payload.clone()) else {
            return Answer::error(ErrorCode::INVALID, "the payload is a build and a cursor");
        };
        match self.0.events(&ask).await {
            Ok(page) => ok(&page),
            Err(refusal) => refusal.answer(),
        }
    }
}

/// `build.cancel`: payload [`BuildRef`], answer `{}`.
pub struct BuildCancel(pub Arc<Builds>);

#[async_trait]
impl CommandHandler for BuildCancel {
    async fn handle(&self, command: &Command) -> Answer {
        let Ok(ask) = serde_json::from_value::<BuildRef>(command.payload.clone()) else {
            return Answer::error(ErrorCode::INVALID, "the payload names a build");
        };
        match self.0.cancel(&ask.build_id).await {
            Ok(()) => Answer::Ok { value: json!({}) },
            Err(refusal) => refusal.answer(),
        }
    }
}

/// `build.prune`: payload [`PruneAsk`], answer [`PruneReport`].
pub struct BuildPrune(pub Arc<Builds>);

#[async_trait]
impl CommandHandler for BuildPrune {
    async fn handle(&self, command: &Command) -> Answer {
        let Ok(ask) = serde_json::from_value::<PruneAsk>(command.payload.clone()) else {
            return Answer::error(ErrorCode::INVALID, "the payload is a prune");
        };
        match self.0.prune(&ask).await {
            Ok(report) => ok(&report),
            Err(refusal) => refusal.answer(),
        }
    }
}

fn ok(value: &impl serde::Serialize) -> Answer {
    match serde_json::to_value(value) {
        Ok(value) => Answer::Ok { value },
        Err(e) => Answer::error(ErrorCode::FAILED, e.to_string()),
    }
}

/// The four handlers, under their names.
#[must_use]
pub fn handlers(builds: &Arc<Builds>) -> Vec<(&'static str, Arc<dyn CommandHandler>)> {
    vec![
        (node::RUN, Arc::new(BuildRun(builds.clone()))),
        (node::EVENTS, Arc::new(BuildEvents(builds.clone()))),
        (node::CANCEL, Arc::new(BuildCancel(builds.clone()))),
        (node::PRUNE, Arc::new(BuildPrune(builds.clone()))),
    ]
}

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
