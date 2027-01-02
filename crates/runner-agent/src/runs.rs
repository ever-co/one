//! One-off and system runs (spec 040 / H19 decisions 8, 13 and 18): `run.start` starts a
//! container that runs a command to its end, `run.status` says where it stands, `run.cancel` stops
//! it.
//!
//! A run starts from a process the node runs (`Workloads::run_spec`) or an image, never
//! restarted, with the labels [`LABEL_RUN`], the workspace and the resource (never `ever.managed`,
//! so the reconcile leaves it alone). A supervisor watches it every [`POLL`]: at its deadline it is
//! stopped (the process's grace, then a kill) and ends `timed_out`; a cancel stops it the same way
//! and it ends `canceled`; otherwise it ends with its exit code, `oom` when the engine killed it for
//! its memory. Then the last lines of its output are kept, its container removed and its scratch
//! directory deleted. A system run may get the agent's tools read-only and a scratch directory; its
//! standard input is written to the container once and never kept.
//!
//! Records live in memory: after the agent restarts, a key it does not know answers `unknown`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::run::{
    HELPER_BIN_SOURCE, HELPER_BIN_TARGET, LABEL_RUN, RunAsk, RunReport, RunStart, SCRATCH_TARGET,
    TAIL_LINES, container_name, tail,
};
use ever_one_node_proto::runtime::{LABEL_RESOURCE, LABEL_WORKSPACE};

use crate::engine::{Engine, Mount};
use crate::link::CommandHandler;
use crate::workloads::Workloads;

/// How often a running run is looked at.
pub const POLL: Duration = Duration::from_millis(500);
/// The grace between the stop signal and the kill.
pub const GRACE_S: u32 = 30;
/// The most runs a node keeps a record of; the oldest ended ones go first.
pub const KEPT: usize = 1_000;

/// One run's record.
#[derive(Debug, Clone)]
struct Record {
    report: RunReport,
    container_id: Option<String>,
    /// The command's exec id, for a run inside a replica (spec 040 decision 16).
    exec: Option<String>,
    /// A host task's process id, where it runs as a process of the host (decision 27).
    pid: Option<u32>,
    scratch: Option<PathBuf>,
    cancel: bool,
}

/// The node's runs.
pub struct Runs {
    workloads: Arc<Workloads>,
    engine: Arc<dyn Engine>,
    scratch_root: PathBuf,
    records: Mutex<BTreeMap<String, Record>>,
    poll: Duration,
    /// Where the host's root is seen from here: `/` (the binary packaging: a host task is a
    /// process of the host), else the container packaging's mount.
    host_root: PathBuf,
    /// The agent's own image (`ONE_AGENT_IMAGE`): a host task's helper in the container
    /// packaging.
    agent_image: Option<String>,
}

/// The longest a host task's output buffer gets before its oldest half goes.
const HOST_OUTPUT_BYTES: usize = 64 * 1024;

/// Whether `name` is a user name of a host (spec 040 decision 27).
fn host_user(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A host task's command (spec 040 decision 27): stopped by the host's `timeout` at its
/// deadline (`TERM`, then `KILL` 30 s later), as `user` through the host's `runuser` unless it is
/// `root`.
#[must_use]
pub fn host_command(user: &str, deadline_s: u32, command: &[String]) -> Vec<String> {
    let mut argv = vec![
        "timeout".to_owned(),
        "--signal=TERM".to_owned(),
        format!("--kill-after={GRACE_S}"),
        format!("{}s", deadline_s.max(1)),
    ];
    if user != "root" {
        argv.extend([
            "runuser".to_owned(),
            "-u".to_owned(),
            user.to_owned(),
            "--".to_owned(),
        ]);
    }
    argv.extend(command.iter().cloned());
    argv
}

/// The helper's command in the container packaging: [`host_command`] in the host's mount,
/// UTS, IPC, network and process namespaces, through the host's `/proc` (mounted read-only at
/// `/host/proc`); its child gets `TERM` when the helper is stopped.
#[must_use]
pub fn helper_command(user: &str, deadline_s: u32, command: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = [
        "nsenter",
        "--mount=/host/proc/1/ns/mnt",
        "--uts=/host/proc/1/ns/uts",
        "--ipc=/host/proc/1/ns/ipc",
        "--net=/host/proc/1/ns/net",
        "--pid=/host/proc/1/ns/pid",
        "--fork",
        "--kill-child=TERM",
        "--",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    argv.extend(host_command(user, deadline_s, command));
    argv
}

impl std::fmt::Debug for Runs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runs").finish_non_exhaustive()
    }
}

/// A 64-bit FNV-1a of `text`, in hex: a run's container name, stable for its key.
fn digest(text: &str) -> String {
    let h = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{h:016x}")
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

impl Runs {
    /// The runs of the node whose workloads are `workloads`; scratch directories under
    /// `state_dir` (the agent's state), else the system's temporary directory.
    #[must_use]
    pub fn new(workloads: Arc<Workloads>, state_dir: Option<PathBuf>) -> Arc<Self> {
        let engine = workloads.engine();
        let scratch_root = state_dir
            .unwrap_or_else(std::env::temp_dir)
            .join("ever-one-runs");
        Arc::new(Self {
            workloads,
            engine,
            scratch_root,
            records: Mutex::new(BTreeMap::new()),
            poll: POLL,
            host_root: PathBuf::from("/"),
            agent_image: None,
        })
    }

    /// The same runs, the host seen at `host_root` and the agent's own image `agent_image`
    /// (spec 040 decision 27: where a host task runs).
    #[must_use]
    pub fn with_host(
        self: Arc<Self>,
        host_root: PathBuf,
        agent_image: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            workloads: self.workloads.clone(),
            engine: self.engine.clone(),
            scratch_root: self.scratch_root.clone(),
            records: Mutex::new(BTreeMap::new()),
            poll: self.poll,
            host_root,
            agent_image,
        })
    }

    fn records(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Record>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where the run `key` stands; `unknown` for a key this node holds no record of.
    #[must_use]
    pub fn status(&self, key: &str) -> RunReport {
        self.records().get(key).map_or_else(
            || RunReport {
                key: key.to_owned(),
                state: "unknown".into(),
                ..RunReport::default()
            },
            |r| r.report.clone(),
        )
    }

    /// Starts `start` once (by its key) and answers where it stands.
    ///
    /// # Errors
    /// A request the node refuses before anything starts (a user run asking for the tools or a
    /// scratch directory, no command). A run that cannot start answers `failed` with its reason.
    pub async fn start(self: &Arc<Self>, start: RunStart) -> Result<RunReport, String> {
        if start.kind != "system" && (start.helper_bin || start.scratch_mib.is_some()) {
            return Err("only a system run mounts the agent's tools or a scratch directory".into());
        }
        if start.command.is_empty() {
            return Err("a run has a command".into());
        }
        let name = container_name(&digest(&start.key));
        {
            let mut records = self.records();
            if let Some(r) = records.get(&start.key) {
                return Ok(r.report.clone());
            }
            records.insert(
                start.key.clone(),
                Record {
                    report: RunReport {
                        key: start.key.clone(),
                        state: "pending".into(),
                        container: Some(name.clone()),
                        ..RunReport::default()
                    },
                    container_id: None,
                    exec: None,
                    pid: None,
                    scratch: None,
                    cancel: false,
                },
            );
            Self::forget_oldest(&mut records);
        }
        if start.exec {
            self.start_exec(&start).await;
            return Ok(self.status(&start.key));
        }
        // A host task where the agent is the host's own process (the binary packaging).
        if let ever_one_node_proto::run::RunTemplate::Host(user) = &start.template
            && self.host_root == std::path::Path::new("/")
        {
            self.start_process(&start, &user.clone());
            return Ok(self.status(&start.key));
        }
        match self.create(&start, &name).await {
            Ok((id, scratch)) => {
                {
                    let mut records = self.records();
                    if let Some(r) = records.get_mut(&start.key) {
                        r.report.state = "running".into();
                        r.report.started_at_ms = Some(now_ms());
                        r.container_id = Some(id.clone());
                        r.scratch = scratch;
                    }
                }
                let runs = self.clone();
                let deadline = Duration::from_secs(u64::from(start.deadline_s.max(1)));
                let key = start.key.clone();
                tokio::spawn(async move { runs.supervise(key, id, deadline).await });
            }
            Err(why) => {
                let mut records = self.records();
                if let Some(r) = records.get_mut(&start.key) {
                    r.report.state = "failed".into();
                    r.report.reason = Some("start_error".into());
                    r.report.error = Some(why);
                    r.report.ended_at_ms = Some(now_ms());
                }
            }
        }
        Ok(self.status(&start.key))
    }

    /// What a host task cannot have (spec 040 decision 27): a user that is not one of a host, no
    /// command, or anything of One's.
    fn host_refusal(start: &RunStart, user: &str) -> Option<String> {
        if !host_user(user) {
            return Some(format!("`{user}` is not a user name of a host"));
        }
        if start.command.is_empty() {
            return Some("a host task has a command".into());
        }
        (!start.env.is_empty()
            || start.stdin.is_some()
            || start.volumes.is_some()
            || start.helper_bin
            || start.scratch_mib.is_some()
            || start.exec)
            .then(|| "a host task takes no variables, input, mounts or mode of One's".into())
    }

    /// A host task's helper container in the container packaging (spec 040 decision 27): the
    /// agent's own image, privileged, as root, with no network of its own and the host's `/proc`
    /// read-only, entering the host's namespaces ([`helper_command`]).
    fn host_spec(
        &self,
        start: &RunStart,
        user: &str,
        name: &str,
    ) -> Result<crate::engine::ContainerSpec, String> {
        if let Some(why) = Self::host_refusal(start, user) {
            return Err(why);
        }
        let image = self.agent_image.clone().ok_or_else(|| {
            "this agent runs in a container without knowing its own image (ONE_AGENT_IMAGE): it \
             runs no host task"
                .to_owned()
        })?;
        Ok(crate::engine::ContainerSpec {
            name: name.to_owned(),
            image,
            entrypoint: helper_command(user, start.deadline_s, &start.command),
            args: Vec::new(),
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
            network: crate::engine::NO_NETWORK.to_owned(),
            alias: name.to_owned(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: Some("0".to_owned()),
            limits: ever_one_node_proto::runtime::Limits::default(),
            restart: ever_one_node_proto::runtime::Restart::Never,
            runtime: ever_one_node_proto::runtime::RuntimeSpec {
                privileged: true,
                ..ever_one_node_proto::runtime::RuntimeSpec::default()
            },
            throttles: Vec::new(),
            mounts: vec![Mount {
                source: "/proc".to_owned(),
                target: "/host/proc".to_owned(),
                read_only: true,
            }],
        })
    }

    /// Starts a host task as a process of the host (the binary packaging, spec 040 decision 27):
    /// [`host_command`], its output kept as it comes. Refused (`failed`, `start_error`) for what a
    /// host task cannot have, or a process that cannot start.
    fn start_process(self: &Arc<Self>, start: &RunStart, user: &str) {
        let started = if let Some(why) = Self::host_refusal(start, user) {
            Err(why)
        } else {
            let argv = host_command(user, start.deadline_s, &start.command);
            tokio::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("`{}` could not start: {e}", argv[0]))
        };
        let mut records = self.records();
        let Some(r) = records.get_mut(&start.key) else {
            return;
        };
        match started {
            Ok(mut child) => {
                r.report.state = "running".into();
                r.report.started_at_ms = Some(now_ms());
                r.report.container = None;
                r.pid = child.id();
                let output = Arc::new(Mutex::new(String::new()));
                for stream in [
                    child
                        .stdout
                        .take()
                        .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
                    child
                        .stderr
                        .take()
                        .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
                ]
                .into_iter()
                .flatten()
                {
                    let output = output.clone();
                    tokio::spawn(async move { read_into(stream, &output).await });
                }
                let runs = self.clone();
                let key = start.key.clone();
                let deadline = Duration::from_secs(u64::from(start.deadline_s.max(1)));
                tokio::spawn(
                    async move { runs.supervise_process(key, child, output, deadline).await },
                );
            }
            Err(why) => {
                r.report.state = "failed".into();
                r.report.reason = Some("start_error".into());
                r.report.error = Some(why);
                r.report.ended_at_ms = Some(now_ms());
                r.report.container = None;
            }
        }
    }

    /// Watches the host task `key`, a process of the host, to its end: on a cancel, `TERM`
    /// (which the host's `timeout` passes on), then a kill after [`GRACE_S`]; past its deadline
    /// and a grace beyond the `timeout` it runs under, a kill.
    async fn supervise_process(
        &self,
        key: String,
        mut child: tokio::process::Child,
        output: Arc<Mutex<String>>,
        deadline: Duration,
    ) {
        let started = Instant::now();
        let grace = Duration::from_secs(GRACE_S.into());
        let mut stopping: Option<(&'static str, Instant)> = None;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status.ok(),
                () = tokio::time::sleep(self.poll) => {}
            }
            let canceled = self.records().get(&key).is_some_and(|r| r.cancel);
            match stopping {
                None if canceled => {
                    stopping = Some(("canceled", Instant::now()));
                    if let Some(pid) = child.id() {
                        let _ = tokio::process::Command::new("kill")
                            .args(["-s", "TERM", &pid.to_string()])
                            .status()
                            .await;
                    }
                }
                None if started.elapsed() >= deadline + grace * 2 => {
                    stopping = Some(("timed_out", Instant::now()));
                    let _ = child.start_kill();
                }
                Some((_, at)) if at.elapsed() >= grace => {
                    let _ = child.start_kill();
                }
                _ => {}
            }
        };
        let code = status.and_then(|s| s.code()).map(i64::from);
        // The host's `timeout` ends 124 when it stopped the command at its deadline.
        let stopped = stopping
            .map(|s| s.0)
            .or_else(|| (code == Some(124)).then_some("timed_out"));
        let text = output
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.end(&key, code, stopped, false, &text);
    }

    /// Starts `start` inside a ready replica of its process (spec 040 decision 16): its command
    /// and its variables over the replica's; the replica's mounts, network and limits. Refused
    /// (`failed`, `start_error`) when no replica is ready, or for what only a container of its
    /// own has.
    async fn start_exec(self: &Arc<Self>, start: &RunStart) {
        let started = if start.helper_bin
            || start.scratch_mib.is_some()
            || start.stdin.is_some()
            || start.no_network
            || start.volumes.is_some()
            || start.cpu_millis > 0
            || start.memory_mib > 0
        {
            Err(
                "a run inside a replica has the replica's mounts, network and limits, and no input"
                    .to_owned(),
            )
        } else {
            match self.workloads.exec_target(start).await {
                Ok((id, name, env)) => self
                    .engine
                    .exec_start(&id, &start.command, &env)
                    .await
                    .map(|exec| (exec, name))
                    .map_err(|e| e.to_string()),
                Err(why) => Err(why),
            }
        };
        let mut records = self.records();
        let Some(r) = records.get_mut(&start.key) else {
            return;
        };
        match started {
            Ok((exec, replica)) => {
                r.report.state = "running".into();
                r.report.started_at_ms = Some(now_ms());
                r.report.container = Some(replica);
                r.exec = Some(exec.clone());
                let runs = self.clone();
                let deadline = Duration::from_secs(u64::from(start.deadline_s.max(1)));
                let key = start.key.clone();
                tokio::spawn(async move { runs.supervise_exec(key, exec, deadline).await });
            }
            Err(why) => {
                r.report.state = "failed".into();
                r.report.reason = Some("start_error".into());
                r.report.error = Some(why);
                r.report.ended_at_ms = Some(now_ms());
                r.report.container = None;
            }
        }
    }

    /// Watches the run `key`, the command `exec` inside a replica, to its end: on a cancel or
    /// past its deadline, `TERM`, then `KILL` after [`GRACE_S`]. A replica that goes ends it.
    async fn supervise_exec(&self, key: String, exec: String, deadline: Duration) {
        let started = Instant::now();
        let mut stopping: Option<(&'static str, Instant)> = None;
        let mut killed = false;
        loop {
            tokio::time::sleep(self.poll).await;
            let canceled = self.records().get(&key).is_some_and(|r| r.cancel);
            match stopping {
                None if canceled || started.elapsed() >= deadline => {
                    stopping = Some((
                        if canceled { "canceled" } else { "timed_out" },
                        Instant::now(),
                    ));
                    let _ = self.engine.exec_signal(&exec, "TERM").await;
                }
                Some((_, at)) if !killed && at.elapsed() >= Duration::from_secs(GRACE_S.into()) => {
                    killed = true;
                    let _ = self.engine.exec_signal(&exec, "KILL").await;
                }
                _ => {}
            }
            let state = match self.engine.exec_state(&exec).await {
                Ok(state) if state.running => continue,
                Ok(state) => state,
                Err(crate::engine::EngineError::NotFound(_)) => crate::engine::ExecState::default(),
                Err(_) => continue,
            };
            self.end(
                &key,
                state.exit_code,
                stopping.map(|s| s.0),
                false,
                &state.output,
            );
            return;
        }
    }

    /// The container of `start`, created and started (its input written), and its scratch
    /// directory.
    async fn create(
        &self,
        start: &RunStart,
        name: &str,
    ) -> Result<(String, Option<PathBuf>), String> {
        let mut labels = start.labels.clone();
        labels.insert(LABEL_RUN.to_owned(), digest(&start.key));
        labels.insert(LABEL_WORKSPACE.to_owned(), start.workspace.clone());
        labels.insert(LABEL_RESOURCE.to_owned(), start.resource.clone());
        let mut spec = match &start.template {
            // A host task in the container packaging: the helper (spec 040 decision 27).
            ever_one_node_proto::run::RunTemplate::Host(user) => {
                let mut spec = self.host_spec(start, user, name)?;
                // The agent's own image is on the host already (it runs from it): a pull is
                // nothing, unless it was removed.
                self.engine
                    .pull(&spec.image)
                    .await
                    .map_err(|e| e.to_string())?;
                spec.labels = labels;
                spec
            }
            _ => self.workloads.run_spec(start, name, labels).await?,
        };
        if start.helper_bin {
            spec.mounts.push(Mount {
                source: HELPER_BIN_SOURCE.to_owned(),
                target: HELPER_BIN_TARGET.to_owned(),
                read_only: true,
            });
        }
        let scratch = match start.scratch_mib {
            Some(_) => {
                let dir = self.scratch_root.join(digest(&start.key));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).map_err(|e| format!("the scratch directory: {e}"))?;
                spec.mounts.push(Mount {
                    source: dir.to_string_lossy().into_owned(),
                    target: SCRATCH_TARGET.to_owned(),
                    read_only: false,
                });
                Some(dir)
            }
            None => None,
        };
        // A container left by an earlier attempt with the same key goes first.
        if let Ok(all) = self.engine.containers().await
            && let Some(old) = all.iter().find(|c| c.name == name)
        {
            let _ = self.engine.remove(&old.id).await;
        }
        // Spec 026 / H05 decision 5: its address is taken while no replica is off its network.
        let turn = self.workloads.address_turn().await;
        let made = match &start.stdin {
            Some(input) => self.engine.create_with_stdin(&spec, input.as_bytes()).await,
            None => match self.engine.create(&spec).await {
                Ok(id) => self.engine.start(&id).await.map(|()| id),
                Err(e) => Err(e),
            },
        };
        drop(turn);
        match made {
            Ok(id) => Ok((id, scratch)),
            Err(e) => {
                // A container the engine made but could not start (a command that is not in the
                // image, a bad mount) goes too: nothing else would remove it.
                if let Ok(all) = self.engine.containers().await
                    && let Some(left) = all.iter().find(|c| c.name == name)
                {
                    let _ = self.engine.remove(&left.id).await;
                }
                if let Some(dir) = &scratch {
                    let _ = std::fs::remove_dir_all(dir);
                }
                Err(e.to_string())
            }
        }
    }

    /// Watches the run `key` (container `id`) to its end.
    async fn supervise(&self, key: String, id: String, deadline: Duration) {
        let started = Instant::now();
        let mut stopping: Option<&'static str> = None;
        loop {
            tokio::time::sleep(self.poll).await;
            let canceled = self.records().get(&key).is_some_and(|r| r.cancel);
            if stopping.is_none() {
                if canceled {
                    stopping = Some("canceled");
                    let _ = self.engine.stop(&id, GRACE_S).await;
                } else if started.elapsed() >= deadline {
                    stopping = Some("timed_out");
                    let _ = self.engine.stop(&id, GRACE_S).await;
                }
            }
            let state = match self.engine.containers().await {
                Ok(all) => all.into_iter().find(|c| c.id == id),
                Err(_) => continue,
            };
            let Some(c) = state else {
                self.finish(&key, &id, None, stopping, false).await;
                return;
            };
            if c.state == "exited" || c.state == "dead" {
                let oom = self
                    .engine
                    .inspect(&id, "")
                    .await
                    .is_ok_and(|i| i.oom_killed);
                self.finish(&key, &id, c.exit_code, stopping, oom).await;
                return;
            }
        }
    }

    /// Records how the run ended, keeps its output's tail, removes its container and scratch.
    async fn finish(
        &self,
        key: &str,
        id: &str,
        exit_code: Option<i64>,
        stopped: Option<&'static str>,
        oom: bool,
    ) {
        let lines = u32::try_from(TAIL_LINES).unwrap_or(20);
        let output = self
            .engine
            .logs(id, None, Some(lines))
            .await
            .map(|l| l.into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        let _ = self.engine.remove(id).await;
        let scratch = self.end(key, exit_code, stopped, oom, &output);
        if let Some(dir) = scratch {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Records how the run `key` ended, with its output's tail; answers its scratch directory.
    fn end(
        &self,
        key: &str,
        exit_code: Option<i64>,
        stopped: Option<&'static str>,
        oom: bool,
        output: &str,
    ) -> Option<PathBuf> {
        let exit = exit_code.and_then(|c| i32::try_from(c).ok());
        let (state, reason) = match (stopped, exit) {
            (Some("canceled"), _) => ("canceled", "killed"),
            (Some(_), _) => ("timed_out", "timeout"),
            (None, _) if oom => ("failed", "oom"),
            (None, Some(0)) => ("succeeded", "completed"),
            (None, Some(_)) => ("failed", "failed"),
            (None, None) => ("failed", "killed"),
        };
        let mut records = self.records();
        let r = records.get_mut(key)?;
        r.report.state = state.into();
        r.report.reason = Some(reason.into());
        r.report.exit_code = exit;
        r.report.ended_at_ms = Some(now_ms());
        r.report.tail = (!output.is_empty()).then(|| tail(output));
        r.scratch.take()
    }

    /// Stops the run `key`; an ended one stays as it ended.
    pub async fn cancel(&self, key: &str) -> RunReport {
        let id = {
            let mut records = self.records();
            match records.get_mut(key) {
                Some(r) if matches!(r.report.state.as_str(), "pending" | "running") => {
                    r.cancel = true;
                    r.container_id.clone()
                }
                _ => None,
            }
        };
        if let Some(id) = id {
            let _ = self.engine.stop(&id, GRACE_S).await;
        }
        self.status(key)
    }

    /// Stops and removes each `ever.run` container this agent holds no record of, and each scratch
    /// directory no record names: what a run left when the agent stopped while it went (records
    /// live in memory). The agent does this when it starts, before it schedules anything. Answers
    /// how many containers went.
    pub async fn sweep(&self) -> usize {
        let (known, scratch): (std::collections::BTreeSet<String>, Vec<PathBuf>) = {
            let records = self.records();
            (
                records.keys().map(|k| digest(k)).collect(),
                records.values().filter_map(|r| r.scratch.clone()).collect(),
            )
        };
        let mut gone = 0;
        if let Ok(all) = self.engine.containers().await {
            for c in all
                .iter()
                .filter(|c| c.labels.get(LABEL_RUN).is_some_and(|d| !known.contains(d)))
            {
                if c.state == "running" || c.state == "restarting" {
                    let _ = self.engine.stop(&c.id, GRACE_S).await;
                }
                if self.engine.remove(&c.id).await.is_ok() {
                    gone += 1;
                    tracing::info!(container = %c.name, "runs: removed a run left from before the agent started");
                }
            }
        }
        if let Ok(dirs) = std::fs::read_dir(&self.scratch_root) {
            for dir in dirs.flatten().map(|d| d.path()) {
                if !scratch.contains(&dir) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        gone
    }

    /// Drops the oldest ended records beyond [`KEPT`].
    fn forget_oldest(records: &mut BTreeMap<String, Record>) {
        if records.len() <= KEPT {
            return;
        }
        let mut ended: Vec<(i64, String)> = records
            .iter()
            .filter_map(|(k, r)| r.report.ended_at_ms.map(|t| (t, k.clone())))
            .collect();
        ended.sort();
        for (_, k) in ended.into_iter().take(records.len() - KEPT) {
            records.remove(&k);
        }
    }

    /// The same runs, looked at every `poll` (tests).
    #[must_use]
    pub fn with_poll(self: Arc<Self>, poll: Duration) -> Arc<Self> {
        Arc::new(Self {
            workloads: self.workloads.clone(),
            engine: self.engine.clone(),
            scratch_root: self.scratch_root.clone(),
            records: Mutex::new(BTreeMap::new()),
            poll,
            host_root: self.host_root.clone(),
            agent_image: self.agent_image.clone(),
        })
    }
}

/// Reads `stream` into `output`, keeping its last [`HOST_OUTPUT_BYTES`].
async fn read_into(
    mut stream: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    output: &Mutex<String>,
) {
    use tokio::io::AsyncReadExt as _;
    let mut buf = [0_u8; 4096];
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            return;
        }
        let mut text = output.lock().unwrap_or_else(PoisonError::into_inner);
        text.push_str(&String::from_utf8_lossy(&buf[..n]));
        if text.len() > HOST_OUTPUT_BYTES {
            let mut cut = text.len() - HOST_OUTPUT_BYTES / 2;
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text.drain(..cut);
        }
    }
}

/// The three handlers, under their names.
#[must_use]
pub fn handlers(runs: &Arc<Runs>) -> Vec<(&'static str, Arc<dyn CommandHandler>)> {
    vec![
        (
            ever_one_node_proto::run::RUN_START,
            Arc::new(RunStartHandler(runs.clone())),
        ),
        (
            ever_one_node_proto::run::RUN_STATUS,
            Arc::new(RunStatusHandler(runs.clone())),
        ),
        (
            ever_one_node_proto::run::RUN_CANCEL,
            Arc::new(RunCancelHandler(runs.clone())),
        ),
    ]
}

fn answer(report: &RunReport) -> Outcome {
    Outcome::Ok {
        value: serde_json::to_value(report).unwrap_or_default(),
    }
}

/// `run.start`.
pub struct RunStartHandler(pub Arc<Runs>);

#[async_trait]
impl CommandHandler for RunStartHandler {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(start) = serde_json::from_value::<RunStart>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a run");
        };
        match self.0.start(start).await {
            Ok(report) => answer(&report),
            Err(why) => Outcome::error(ErrorCode::INVALID, why),
        }
    }
}

/// `run.status`.
pub struct RunStatusHandler(pub Arc<Runs>);

#[async_trait]
impl CommandHandler for RunStatusHandler {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(ask) = serde_json::from_value::<RunAsk>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload names a run");
        };
        answer(&self.0.status(&ask.key))
    }
}

/// `run.cancel`.
pub struct RunCancelHandler(pub Arc<Runs>);

#[async_trait]
impl CommandHandler for RunCancelHandler {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(ask) = serde_json::from_value::<RunAsk>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload names a run");
        };
        answer(&self.0.cancel(&ask.key).await)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "a test: a failed assertion is the failure"
    )]

    use std::sync::Arc;
    use std::time::Duration;

    use ever_one_node_proto::run::{
        HELPER_BIN_TARGET, LABEL_RUN, RunReport, RunStart, RunTemplate, SCRATCH_TARGET,
        container_name,
    };

    use super::{Runs, digest};
    use crate::engine::FakeEngine;
    use crate::workloads::Workloads;

    const IMAGE: &str = "ghcr.io/acme/tools@sha256:00000000000000000000000000000000000000000000000000000000000000aa";

    fn runs() -> (Arc<FakeEngine>, Arc<Runs>) {
        let engine = Arc::new(FakeEngine::new());
        let workloads = Arc::new(Workloads::new(engine.clone(), None));
        let runs = Runs::new(workloads, None).with_poll(Duration::from_millis(5));
        (engine, runs)
    }

    fn start(key: &str, command: &[&str]) -> RunStart {
        RunStart {
            key: key.to_owned(),
            kind: "user".into(),
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: "res_1".into(),
            template: RunTemplate::Image(IMAGE.into()),
            command: command.iter().map(|s| (*s).to_owned()).collect(),
            env: Vec::new(),
            volumes: None,
            helper_bin: false,
            scratch_mib: None,
            no_network: true,
            cpu_millis: 0,
            memory_mib: 0,
            deadline_s: 60,
            labels: std::collections::BTreeMap::new(),
            stdin: None,
            exec: false,
        }
    }

    async fn ended(runs: &Runs, key: &str) -> RunReport {
        for _ in 0..12_000 {
            let r = runs.status(key);
            if !matches!(r.state.as_str(), "pending" | "running") {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the run never ended: {:?}", runs.status(key));
    }

    #[tokio::test]
    async fn a_run_ends_with_its_exit_code_and_its_container_is_removed() {
        let (engine, runs) = runs();
        runs.start(start("ok", &["echo", "hello"])).await.unwrap();
        let r = ended(&runs, "ok").await;
        assert_eq!((r.state.as_str(), r.exit_code), ("succeeded", Some(0)));
        assert_eq!(r.reason.as_deref(), Some("completed"));
        assert_eq!(r.tail.as_deref(), Some("hello"));
        let name = container_name(&digest("ok"));
        assert!(engine.spec(&name).is_none(), "the container is removed");

        runs.start(start("bad", &["sh", "-c", "exit 3"]))
            .await
            .unwrap();
        let r = ended(&runs, "bad").await;
        assert_eq!(
            (r.state.as_str(), r.exit_code, r.reason.as_deref()),
            ("failed", Some(3), Some("failed"))
        );

        runs.start(start("oom", &["oom"])).await.unwrap();
        let r = ended(&runs, "oom").await;
        assert_eq!(
            (r.state.as_str(), r.reason.as_deref()),
            ("failed", Some("oom"))
        );
    }

    #[tokio::test]
    async fn a_run_that_cannot_start_fails_and_leaves_no_container() {
        let (engine, runs) = runs();
        engine.refuse_start(
            IMAGE,
            "exec: \"migrat\": executable file not found in $PATH",
        );
        let r = runs.start(start("typo", &["migrat"])).await.unwrap();
        assert_eq!(
            (r.state.as_str(), r.reason.as_deref()),
            ("failed", Some("start_error"))
        );
        assert!(
            r.error.as_deref().is_some_and(|e| e.contains("migrat")),
            "{r:?}"
        );
        let name = container_name(&digest("typo"));
        assert!(
            engine.spec(&name).is_none(),
            "the created container is removed"
        );
    }

    #[tokio::test]
    async fn a_run_left_from_before_the_agent_started_is_swept() {
        let (engine, runs) = runs();
        engine.add_foreign(
            "ever-run-0123456789abcdef",
            &[(LABEL_RUN, "0123456789abcdef")],
        );
        engine.add_foreign("someone-elses", &[("app", "theirs")]);
        runs.start(start("mine", &["sleep", "600"])).await.unwrap();
        assert_eq!(runs.sweep().await, 1);
        assert!(engine.spec("ever-run-0123456789abcdef").is_none());
        assert!(
            engine.spec("someone-elses").is_some(),
            "not a run: left alone"
        );
        assert!(
            engine.spec(&container_name(&digest("mine"))).is_some(),
            "a run with a record stays"
        );
        runs.cancel("mine").await;
    }

    #[tokio::test]
    async fn the_same_key_is_the_same_run() {
        let (engine, runs) = runs();
        runs.start(start("once", &["sleep", "600"])).await.unwrap();
        runs.start(start("once", &["sleep", "600"])).await.unwrap();
        let creates = engine
            .take_calls()
            .iter()
            .filter(|c| c.starts_with("create ever-run-"))
            .count();
        assert_eq!(creates, 1);
        runs.cancel("once").await;
    }

    #[tokio::test]
    async fn a_run_past_its_deadline_is_stopped_and_timed_out() {
        let (_engine, runs) = runs();
        let mut long = start("slow", &["sleep", "600"]);
        long.deadline_s = 1;
        runs.start(long).await.unwrap();
        let r = ended(&runs, "slow").await;
        assert_eq!(
            (r.state.as_str(), r.reason.as_deref()),
            ("timed_out", Some("timeout"))
        );
    }

    #[tokio::test]
    async fn a_cancel_stops_a_run_and_leaves_an_ended_one_as_it_ended() {
        let (_engine, runs) = runs();
        runs.start(start("long", &["sleep", "600"])).await.unwrap();
        runs.cancel("long").await;
        let r = ended(&runs, "long").await;
        assert_eq!(
            (r.state.as_str(), r.reason.as_deref()),
            ("canceled", Some("killed"))
        );
        runs.start(start("done", &["echo", "x"])).await.unwrap();
        ended(&runs, "done").await;
        assert_eq!(runs.cancel("done").await.state, "succeeded");
        // A key the node never saw.
        assert_eq!(runs.status("nobody").state, "unknown");
    }

    #[tokio::test]
    async fn a_system_run_gets_the_tools_a_scratch_directory_and_its_input_a_user_run_does_not() {
        let (engine, runs) = runs();
        let mut user = start("user", &["echo", "x"]);
        user.helper_bin = true;
        assert!(runs.start(user).await.is_err(), "a user run with the tools");

        let mut system = start("system", &["sleep", "600"]);
        system.kind = "system".into();
        system.helper_bin = true;
        system.scratch_mib = Some(64);
        system.stdin = Some("https://bucket.example/part-1?sig=s3cr3t".into());
        runs.start(system).await.unwrap();
        let name = container_name(&digest("system"));
        let spec = engine.spec(&name).unwrap();
        assert!(
            spec.mounts
                .iter()
                .any(|m| m.target == HELPER_BIN_TARGET && m.read_only)
        );
        let scratch = spec
            .mounts
            .iter()
            .find(|m| m.target == SCRATCH_TARGET)
            .unwrap();
        assert!(std::path::Path::new(&scratch.source).is_dir());
        assert_eq!(spec.network, "none");
        assert_eq!(
            spec.labels.get(LABEL_RUN).map(String::as_str),
            Some(digest("system").as_str())
        );
        assert!(
            !spec
                .labels
                .contains_key(ever_one_node_proto::runtime::MANAGED)
        );
        // The input reached the container; only its length is known here.
        assert_eq!(engine.stdin_bytes(&name), Some(40));
        assert!(!format!("{spec:?}").contains("s3cr3t"));
        let source = scratch.source.clone();
        runs.cancel("system").await;
        ended(&runs, "system").await;
        assert!(
            !std::path::Path::new(&source).exists(),
            "the scratch directory is emptied"
        );
    }

    #[tokio::test]
    async fn a_process_the_node_does_not_run_cannot_template_a_run() {
        let (_engine, runs) = runs();
        let mut r = start("ghost", &["echo", "x"]);
        r.template = RunTemplate::Process("web".into());
        let report = runs.start(r).await.unwrap();
        assert_eq!(
            (report.state.as_str(), report.reason.as_deref()),
            ("failed", Some("start_error"))
        );
        assert!(report.error.unwrap().contains("does not run on this node"));
    }

    /// On a real engine (CI's `node-sandbox` job sets `EVER_ONE_IMAGE_IT` to an image with a
    /// shell): a run reads its standard input and prints it, writes its scratch directory, and a
    /// run past its deadline is stopped (spec 040's helper run).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_on_a_real_engine() {
        let Ok(image) = std::env::var("EVER_ONE_IMAGE_IT") else {
            return;
        };
        let engine: Arc<dyn crate::engine::Engine> = Arc::new(
            crate::engine::docker::DockerEngine::connect(std::path::Path::new(
                "/var/run/docker.sock",
            ))
            .unwrap(),
        );
        let workloads = Arc::new(Workloads::new(engine, None));
        let runs = Runs::new(workloads, None).with_poll(Duration::from_millis(100));
        let tag = ulid::Ulid::new().to_string().to_lowercase();
        let mut input = start(
            &format!("it-in-{tag}"),
            &["sh", "-c", "cat; echo; ls -d /ever/scratch"],
        );
        input.template = RunTemplate::Image(image.clone());
        input.kind = "system".into();
        input.scratch_mib = Some(16);
        input.stdin = Some("the-input".into());
        runs.start(input).await.unwrap();
        let r = ended(&runs, &format!("it-in-{tag}")).await;
        assert_eq!(
            (r.state.as_str(), r.exit_code),
            ("succeeded", Some(0)),
            "{r:?}"
        );
        let tail = r.tail.unwrap_or_default();
        assert!(
            tail.contains("the-input") && tail.contains("/ever/scratch"),
            "{tail}"
        );

        let mut slow = start(&format!("it-slow-{tag}"), &["sleep", "600"]);
        slow.template = RunTemplate::Image(image);
        slow.deadline_s = 2;
        runs.start(slow).await.unwrap();
        let r = ended(&runs, &format!("it-slow-{tag}")).await;
        assert_eq!(r.state, "timed_out", "{r:?}");
    }

    /// A host task's run (spec 040 decision 27) on `runs`.
    fn host(key: &str, user: &str, command: &[&str]) -> RunStart {
        let mut r = start(key, command);
        r.template = RunTemplate::Host(user.into());
        r
    }

    /// Spec 040 decision 27, the container packaging: a host task runs in a helper of the
    /// agent's own image, privileged, as root, with no network and the host's `/proc` read-only,
    /// entering the host's namespaces under the host's `timeout`, as `runuser` for another user;
    /// it ends with its command's code. Refused: a user that is not one, a variable of One's, and
    /// an agent that does not know its image.
    #[tokio::test]
    async fn a_host_task_runs_in_the_agents_helper_in_the_hosts_namespaces() {
        let (engine, runs) = runs();
        let runs = runs.with_host("/host".into(), Some(IMAGE.into()));
        runs.start(host("ok", "root", &["echo", "hello"]))
            .await
            .unwrap();
        let r = ended(&runs, "ok").await;
        assert_eq!(
            (r.state.as_str(), r.exit_code, r.tail.as_deref()),
            ("succeeded", Some(0), Some("hello"))
        );
        runs.start(host("bad", "root", &["sh", "-c", "exit 3"]))
            .await
            .unwrap();
        let r = ended(&runs, "bad").await;
        assert_eq!((r.state.as_str(), r.exit_code), ("failed", Some(3)));

        runs.start(host("long", "backup", &["sleep", "600"]))
            .await
            .unwrap();
        let spec = engine.spec(&container_name(&digest("long"))).unwrap();
        assert_eq!(spec.image, IMAGE);
        assert_eq!(spec.entrypoint[0], "nsenter");
        assert!(
            spec.entrypoint
                .contains(&"--pid=/host/proc/1/ns/pid".to_owned())
        );
        let at = spec.entrypoint.iter().position(|a| a == "runuser").unwrap();
        assert_eq!(spec.entrypoint[at + 1..at + 4], ["-u", "backup", "--"]);
        assert!(
            spec.entrypoint.iter().any(|a| a == "60s"),
            "the run's deadline"
        );
        assert!(spec.runtime.privileged);
        assert_eq!(
            (spec.user.as_deref(), spec.network.as_str()),
            (Some("0"), "none")
        );
        assert_eq!(
            spec.mounts
                .iter()
                .map(|m| (m.source.as_str(), m.target.as_str(), m.read_only))
                .collect::<Vec<_>>(),
            [("/proc", "/host/proc", true)]
        );
        runs.cancel("long").await;
        assert_eq!(ended(&runs, "long").await.state, "canceled");

        for (key, start) in [
            ("user", host("user", "Root", &["id"])),
            ("vars", {
                let mut r = host("vars", "root", &["id"]);
                r.env.push(ever_one_node_proto::run::RunEnv {
                    name: "KEY".into(),
                    value: Some("v".into()),
                    value_from: None,
                });
                r
            }),
        ] {
            runs.start(start).await.unwrap();
            let r = ended(&runs, key).await;
            assert_eq!(
                (r.state.as_str(), r.reason.as_deref()),
                ("failed", Some("start_error")),
                "{key}"
            );
        }
        let unknown = Runs::new(
            Arc::new(Workloads::new(Arc::new(FakeEngine::new()), None)),
            None,
        )
        .with_poll(Duration::from_millis(5))
        .with_host("/host".into(), None);
        unknown.start(host("image", "root", &["id"])).await.unwrap();
        let r = ended(&unknown, "image").await;
        assert!(r.error.unwrap().contains("ONE_AGENT_IMAGE"));
    }

    /// The host's `timeout` stops a host task at its deadline, and `runuser` runs it as another
    /// user than `root`; inside the helper, the host's namespaces come first.
    #[test]
    fn a_host_tasks_command_is_timed_and_runs_as_its_user() {
        let command = vec!["df".to_owned(), "-h".to_owned()];
        assert_eq!(
            super::host_command("root", 60, &command),
            [
                "timeout",
                "--signal=TERM",
                "--kill-after=30",
                "60s",
                "df",
                "-h"
            ]
        );
        assert_eq!(
            super::host_command("backup", 60, &command)[4..],
            ["runuser", "-u", "backup", "--", "df", "-h"]
        );
        let helper = super::helper_command("root", 60, &command);
        assert_eq!(
            helper[..helper.iter().position(|a| a == "--").unwrap()].last(),
            Some(&"--kill-child=TERM".to_owned())
        );
        assert_eq!(helper.last().map(String::as_str), Some("-h"));
    }

    /// The binary packaging: a host task is a process of the host, its code and output kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_task_is_a_process_of_the_host_in_the_binary_packaging() {
        let (_engine, runs) = runs();
        let runs = runs.with_host("/".into(), None);
        runs.start(host("proc", "root", &["sh", "-c", "echo out; exit 3"]))
            .await
            .unwrap();
        let r = ended(&runs, "proc").await;
        assert_eq!(
            (r.state.as_str(), r.exit_code, r.tail.as_deref()),
            ("failed", Some(3), Some("out"))
        );
    }
}
