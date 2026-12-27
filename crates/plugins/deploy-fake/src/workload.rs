//! `workload-fake` — the in-memory workload target (spec 024 / H03): the second provider of the
//! [`WorkloadTarget`] contract, for unit tests, end-to-end tests and offline development.
//!
//! It keeps, per target and per subject, the processes, routes and volumes it was asked to run,
//! and behaves like a small real target:
//!
//! - **Readiness takes observations.** A new or replaced process is `starting` until it has been
//!   observed [`NORMAL_TICKS`] times ([`SLOW_TICKS`] under [`Profile::Slow`]); a caller that
//!   assumes "applied means running" fails against the fake as it would against a real target.
//! - **A replace is health-gated.** While the new definition is not ready, the previous one keeps
//!   serving ([`WorkloadFake::serving`]); applying the previous definition again restores it at
//!   once.
//! - **Processes follow the conformance image contract**
//!   ([`ever_one_deploy_api::workload_target::conformance`]): an environment variable makes a
//!   process fail its readiness probe or crash in a loop.
//! - **Apply and destroy are idempotent by key**, and a retried apply finishes what an earlier
//!   attempt left, each change exactly once.
//!
//! **Fault profiles** ([`Profile`]) are read from the target's `config` (`{"profile": "flaky",
//! "p": 0.3}`), so a fake target created through the API misbehaves on request, or set with
//! [`WorkloadFake::set_profile`]. **Effect counters** ([`Effects`]) say what the fake was asked
//! and what it changed: a dry run must leave [`Effects::writes`] where it was.
//!
//! `capabilities` in the target's `config` replaces the fake's own (everything a base adapter can
//! claim), so a test builds a target that lacks UDP, volumes or `exec`; a verb whose capability is
//! false answers `Unsupported`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_deploy_api::workload::{JobMode, Process, RestartPolicy, Workload};
use ever_one_deploy_api::workload_target::{
    Applied, Capabilities, Change, Condition, ExecInput, ExecMode, ExecOutput, ExecPeer,
    ExecRequest, ExecSession, ExitInfo, ExportArtifacts, HttpRequest, HttpResponse, IdempotencyKey,
    LogLine, LogOutput, LogQuery, LogStream, MetricPoint, MetricSeries, MetricsQuery, Observed,
    PartObserved, Plan, PlanAction, PreviousDefinition, ProcessObserved, ProcessState, Protocols,
    RunHandle, RunKind, RunReason, RunRequest, RunState, RunStatus, Series, Subject, TargetCx,
    TargetError, TargetKind, TargetRow, VolumeSupport, WorkloadTarget, conformance, template_hash,
};
use serde_json::Value;
use tokio::time::Instant;

/// Observations a new process needs before it is ready.
pub const NORMAL_TICKS: u32 = 2;
/// The same under [`Profile::Slow`].
pub const SLOW_TICKS: u32 = 6;
/// Restarts after which a crashing process is reported `degraded`.
pub const CRASH_LOOP_AFTER: u32 = 2;
/// How many idempotency keys a target remembers.
const KEYS_KEPT: usize = 4096;
/// How many log lines a subject keeps.
const LOG_LINES_KEPT: usize = 10_000;

/// How the fake misbehaves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Profile {
    /// It does not.
    Normal,
    /// Every call takes [`Profile::SLOW_LATENCY`] and readiness takes [`SLOW_TICKS`] observations.
    Slow,
    /// Each call fails with this probability (at most 0.9). A failing apply or destroy has, half
    /// the time, already taken effect: only its answer is lost. The failures follow a generator
    /// seeded by the target's `config.seed` (or, without one, its id): the same seed and the same
    /// calls fail the same way.
    Flaky(f64),
    /// The first attempt of every apply stops halfway through its changes; a retry with the same
    /// key finishes the rest.
    CrashMidApply,
    /// The target is unreachable for this long after its first call, then answers.
    Partition(Duration),
}

impl Profile {
    /// What a call costs under [`Profile::Slow`].
    pub const SLOW_LATENCY: Duration = Duration::from_millis(5);

    /// The profile a target's `config` names: `profile` is `normal`, `slow`, `flaky` (with `p`,
    /// default 0.3), `crash-mid-apply` or `partition` (with `partition_ms`, default 200).
    #[must_use]
    pub fn from_config(config: &Value) -> Self {
        match config.get("profile").and_then(Value::as_str) {
            Some("slow") => Self::Slow,
            Some("flaky") => Self::Flaky(config.get("p").and_then(Value::as_f64).unwrap_or(0.3)),
            Some("crash-mid-apply") => Self::CrashMidApply,
            Some("partition") => Self::Partition(Duration::from_millis(
                config
                    .get("partition_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(200),
            )),
            _ => Self::Normal,
        }
    }

    const fn ticks(self) -> u32 {
        if matches!(self, Self::Slow) {
            SLOW_TICKS
        } else {
            NORMAL_TICKS
        }
    }
}

/// What a fake target was asked and what it changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Effects {
    /// `plan` calls answered.
    pub plans: u64,
    /// `observe` calls answered.
    pub observes: u64,
    /// `apply` calls that reached the target.
    pub applies: u64,
    /// Applies answered from a key seen before, with no effect.
    pub replays: u64,
    /// `destroy` calls that reached the target.
    pub destroys: u64,
    /// Processes, routes and volumes created.
    pub created: u64,
    /// Changed in place.
    pub updated: u64,
    /// Processes replaced.
    pub replaced: u64,
    /// Processes, routes and volumes removed.
    pub deleted: u64,
    /// Failures the profile injected.
    pub faults: u64,
}

impl Effects {
    /// Everything that changed what runs: zero across a dry run.
    #[must_use]
    pub const fn writes(&self) -> u64 {
        self.created + self.updated + self.replaced + self.deleted
    }
}

#[derive(Clone)]
struct Def {
    spec: Process,
    spec_hash: String,
    template_hash: String,
}

impl Def {
    fn of(spec: &Process) -> Self {
        let mut one = Workload::empty();
        one.processes.push(spec.clone());
        let spec_hash = one.process_hashes().remove(&spec.name).unwrap_or_default();
        Self {
            spec: spec.clone(),
            spec_hash,
            template_hash: template_hash(spec),
        }
    }

    fn behavior(&self) -> &str {
        self.spec
            .env
            .iter()
            .find(|e| e.name == conformance::BEHAVIOR_ENV)
            .and_then(|e| e.value.as_deref())
            .unwrap_or(conformance::HEALTHY)
    }
}

struct Proc {
    now: Def,
    ready: u32,
    warmup: u32,
    restarts: u32,
    last_exit: Option<ExitInfo>,
    /// The definition that still serves while `now` is not ready.
    previous: Option<Def>,
    /// Files the process wrote outside its named volumes (its container, a tmpfs): gone when it
    /// is replaced (spec 034 / H13).
    scratch: BTreeMap<String, Vec<u8>>,
}

impl Proc {
    /// A one-shot process (`restart: never`, a release command): it runs once and exits, `0`
    /// unless it crashes; one that runs forever never does.
    fn one_shot(&mut self) -> Option<(LogOutput, String)> {
        if self.last_exit.is_some() {
            return None;
        }
        match self.now.behavior() {
            conformance::RUNS_FOREVER => {
                if self.warmup > 0 {
                    self.warmup -= 1;
                    if self.warmup == 0 {
                        self.ready = self.now.spec.replicas;
                    }
                }
                None
            }
            conformance::CRASH_LOOP => {
                self.ready = 0;
                self.warmup = 0;
                self.last_exit = Some(ExitInfo {
                    code: 1,
                    reason: Some("error".into()),
                });
                Some((LogOutput::Stderr, "exited with code 1".to_owned()))
            }
            _ => {
                self.warmup = self.warmup.saturating_sub(1);
                if self.warmup > 0 {
                    return None;
                }
                self.ready = 0;
                self.last_exit = Some(ExitInfo {
                    code: 0,
                    reason: Some("completed".into()),
                });
                Some((
                    LogOutput::Stdout,
                    format!(
                        "ran `{}`, exited with code 0",
                        self.now.spec.command.join(" ")
                    ),
                ))
            }
        }
    }
}

#[derive(Default)]
struct Stored {
    /// Whose workload it is (set by the first apply).
    subject: Option<Subject>,
    procs: BTreeMap<String, Proc>,
    routes: BTreeMap<String, String>,
    volumes: BTreeMap<String, String>,
    applied: Option<Workload>,
    logs: VecDeque<LogLine>,
}

/// The next log cursor. One counter for the whole process: a cursor handed out before a workload
/// was destroyed and created again still sorts before every later line.
static NEXT_CURSOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Stored {
    fn log(&mut self, process: &str, replica: u32, output: LogOutput, message: String) {
        let cursor = NEXT_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.logs.len() >= LOG_LINES_KEPT {
            self.logs.pop_front();
        }
        self.logs.push_back(LogLine {
            cursor: format!("{cursor:020}"),
            process: process.to_owned(),
            replica,
            output,
            time_unix_ms: i64::try_from(
                time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
            )
            .unwrap_or(i64::MAX),
            message,
        });
    }

    fn is_empty(&self) -> bool {
        self.procs.is_empty() && self.routes.is_empty() && self.volumes.is_empty()
    }

    /// One observation: time passes for every process.
    fn tick(&mut self) {
        let mut lines = Vec::new();
        for (name, p) in &mut self.procs {
            // A process asking for no replicas (a job's, which its job starts: spec 040 / H19)
            // never runs on its own; it reads as running at 0 of 0, as on a node.
            if p.now.spec.restart == RestartPolicy::Never && p.now.spec.replicas > 0 {
                if let Some((output, message)) = p.one_shot() {
                    lines.push((name.clone(), output, message));
                }
                continue;
            }
            match p.now.behavior() {
                conformance::CRASH_LOOP => {
                    p.restarts += 1;
                    p.ready = 0;
                    p.warmup = 0;
                    p.last_exit = Some(ExitInfo {
                        code: 1,
                        reason: Some("error".into()),
                    });
                    lines.push((
                        name.clone(),
                        LogOutput::Stderr,
                        "exited with code 1".to_owned(),
                    ));
                }
                conformance::PROBE_FAILS => {
                    p.warmup = p.warmup.saturating_sub(1);
                }
                _ => {
                    if p.warmup > 0 {
                        p.warmup -= 1;
                        if p.warmup == 0 {
                            p.ready = p.now.spec.replicas;
                            p.previous = None;
                            lines.push((
                                name.clone(),
                                LogOutput::Stdout,
                                format!("ready, {} replica(s)", p.ready),
                            ));
                        }
                    }
                }
            }
        }
        for (name, output, message) in lines {
            self.log(&name, 0, output, message);
        }
    }

    fn observed(&self, subject: &Subject) -> Observed {
        let processes = self
            .procs
            .iter()
            .map(|(name, p)| {
                let behavior = p.now.behavior();
                let ended = p.now.spec.restart == RestartPolicy::Never && p.last_exit.is_some();
                let (state, mut conditions) = match behavior {
                    _ if ended => (ProcessState::Stopped, Vec::new()),
                    conformance::CRASH_LOOP => {
                        let looping = p.restarts >= CRASH_LOOP_AFTER;
                        (
                            if looping {
                                ProcessState::Degraded
                            } else {
                                ProcessState::Starting
                            },
                            vec![Condition {
                                kind: "crash-loop".into(),
                                status: looping,
                                reason: Some("exit-code-1".into()),
                                message: Some(format!("restarted {} time(s)", p.restarts)),
                            }],
                        )
                    }
                    conformance::PROBE_FAILS if p.warmup == 0 => (
                        ProcessState::NotReady,
                        vec![Condition {
                            kind: "ready".into(),
                            status: false,
                            reason: Some("probe-failed".into()),
                            message: Some("the readiness probe does not pass".into()),
                        }],
                    ),
                    _ if p.warmup > 0 => (ProcessState::Starting, Vec::new()),
                    _ => (
                        ProcessState::Running,
                        vec![Condition {
                            kind: "ready".into(),
                            status: true,
                            reason: None,
                            message: None,
                        }],
                    ),
                };
                conditions.push(Condition {
                    kind: "serving".into(),
                    status: p.ready > 0 || p.previous.is_some(),
                    reason: (p.ready == 0 && p.previous.is_some())
                        .then(|| "previous-definition".to_owned()),
                    message: None,
                });
                ProcessObserved {
                    name: name.clone(),
                    spec_hash: Some(p.now.spec_hash.clone()),
                    template_hash: Some(p.now.template_hash.clone()),
                    desired_replicas: p.now.spec.replicas,
                    ready_replicas: p.ready,
                    previous: p.previous.as_ref().map(|d| PreviousDefinition {
                        spec_hash: Some(d.spec_hash.clone()),
                        image_digest: Some(d.spec.image.digest.clone()),
                        ready_replicas: d.spec.replicas,
                    }),
                    image_digest: Some(p.now.spec.image.digest.clone()),
                    restarts: p.restarts,
                    last_exit: p.last_exit.clone(),
                    state,
                    conditions,
                }
            })
            .collect();
        let parts = |map: &BTreeMap<String, String>| {
            map.iter()
                .map(|(name, hash)| PartObserved {
                    name: name.clone(),
                    hash: Some(hash.clone()),
                })
                .collect()
        };
        Observed {
            subject: subject.clone(),
            processes,
            routes: parts(&self.routes),
            volumes: parts(&self.volumes),
        }
    }

    /// Makes `spec` the process's definition. Returns whether anything changed.
    fn set_process(&mut self, effects: &mut Effects, spec: &Process, ticks: u32) -> bool {
        let def = Def::of(spec);
        let Some(p) = self.procs.get_mut(&spec.name) else {
            effects.created += 1;
            let reference = spec.image.reference();
            self.procs.insert(
                spec.name.clone(),
                Proc {
                    now: def,
                    ready: 0,
                    warmup: ticks,
                    restarts: 0,
                    last_exit: None,
                    previous: None,
                    scratch: BTreeMap::new(),
                },
            );
            self.log(
                &spec.name,
                0,
                LogOutput::Stdout,
                format!("pulling {reference}"),
            );
            for replica in 0..spec.replicas.max(1) {
                self.log(&spec.name, replica, LogOutput::Stdout, "started".to_owned());
            }
            return true;
        };
        if p.now.spec_hash == def.spec_hash {
            return false;
        }
        if p.now.template_hash == def.template_hash {
            effects.updated += 1;
            if spec.replicas > p.now.spec.replicas {
                p.warmup = p.warmup.max(ticks);
            }
            p.ready = p.ready.min(spec.replicas);
            let message = format!("replicas {} → {}", p.now.spec.replicas, spec.replicas);
            p.now = def;
            self.log(&spec.name, 0, LogOutput::Stdout, message);
            return true;
        }
        effects.replaced += 1;
        let back = p
            .previous
            .as_ref()
            .is_some_and(|prev| prev.spec_hash == def.spec_hash);
        if back {
            // The definition asked for is the one still serving: nothing has to start.
            p.ready = spec.replicas;
            p.warmup = 0;
            p.previous = None;
        } else {
            if p.ready > 0 {
                p.previous = Some(p.now.clone());
            }
            p.ready = 0;
            p.warmup = ticks;
        }
        p.restarts = 0;
        p.last_exit = None;
        // A new container: what the old one wrote outside its named volumes is gone.
        p.scratch.clear();
        let reference = spec.image.reference();
        p.now = def;
        self.log(
            &spec.name,
            0,
            LogOutput::Stdout,
            format!("rolling to {reference}"),
        );
        true
    }

    fn apply_line(
        &mut self,
        effects: &mut Effects,
        desired: &Workload,
        part: Part,
        change: &Change,
        ticks: u32,
    ) -> bool {
        match part {
            Part::Process => {
                if change.action == PlanAction::Delete {
                    let gone = self.procs.remove(&change.name).is_some();
                    if gone {
                        effects.deleted += 1;
                        self.log(&change.name, 0, LogOutput::Stdout, "stopped".to_owned());
                    }
                    return gone;
                }
                desired
                    .processes
                    .iter()
                    .find(|p| p.name == change.name)
                    .is_some_and(|spec| self.set_process(effects, spec, ticks))
            }
            Part::Route => {
                let hash = desired
                    .routes
                    .iter()
                    .find(|r| r.name == change.name)
                    .map(hash_of);
                set_part(&mut self.routes, effects, &change.name, hash)
            }
            Part::Volume => {
                let hash = desired
                    .volumes
                    .iter()
                    .find(|v| v.name == change.name)
                    .map(hash_of);
                set_part(&mut self.volumes, effects, &change.name, hash)
            }
        }
    }
}

fn hash_of<T: serde::Serialize>(part: &T) -> String {
    ever_one_deploy_api::workload::sha256(&ever_one_deploy_api::workload::canonical_json(
        &serde_json::to_value(part).unwrap_or(Value::Null),
    ))
}

fn set_part(
    map: &mut BTreeMap<String, String>,
    effects: &mut Effects,
    name: &str,
    hash: Option<String>,
) -> bool {
    match (map.get(name), hash) {
        (None, None) => false,
        (Some(_), None) => {
            map.remove(name);
            effects.deleted += 1;
            true
        }
        (Some(now), Some(hash)) if *now == hash => false,
        (now, Some(hash)) => {
            if now.is_some() {
                effects.updated += 1;
            } else {
                effects.created += 1;
            }
            map.insert(name.to_owned(), hash);
            true
        }
    }
}

#[derive(Clone, Copy)]
enum Part {
    Process,
    Route,
    Volume,
}

#[derive(Default)]
struct TargetState {
    subjects: BTreeMap<String, Stored>,
    applied: BTreeMap<String, Applied>,
    applied_order: VecDeque<String>,
    /// Applies an attempt left unfinished, by key: what that attempt changed.
    in_flight: BTreeMap<String, Vec<String>>,
    destroyed: BTreeSet<String>,
    rng: Option<u64>,
    partition_until: Option<Instant>,
    unreachable: bool,
    profile: Option<Profile>,
    effects: Effects,
    /// Named volumes' data, by data name: an apply creates and grows it, only a volume delete
    /// removes it (spec 034 / H13 decision 9).
    data: BTreeMap<String, volumes::Data>,
    /// One-off and system runs, by run key (spec 040).
    runs: BTreeMap<String, FakeRun>,
    /// Each resource's suspended jobs, as `suspend_jobs` last set them (spec 040).
    suspended: BTreeMap<String, Vec<String>>,
    /// The server tasks run, by key, in order: `(key, task)` (spec 040 decision 26).
    server_tasks: Vec<(String, String)>,
    /// Server tasks that fail, with why.
    failing_tasks: BTreeMap<String, String>,
}

/// A run the fake started: what it was asked (never a variable's value, nor its input), and
/// where it stands.
#[derive(Debug, Clone)]
pub struct FakeRun {
    /// The workload it ran in.
    pub subject: String,
    /// The request's kind.
    pub kind: RunKind,
    /// The command.
    pub command: Vec<String>,
    /// The template process, or the image.
    pub template: String,
    /// How many bytes it was given on its standard input.
    pub stdin_bytes: usize,
    /// The variables' names (their values are not kept).
    pub env_names: Vec<String>,
    /// Whether it ran inside a replica of its process (spec 040 decision 16).
    pub exec: bool,
    /// The host user a host task ran as (spec 040 decision 27).
    pub host_as: Option<String>,
    /// Where it stands.
    pub status: RunStatus,
}

/// A system run of `ever-backup-helper dump` (spec 036 / H15): the helper's fake dump of its
/// standard input, off the async threads; its figures (or its failure, as printed) are the tail.
async fn helper_dump(request: &RunRequest) -> Option<RunStatus> {
    let helper = request.kind == RunKind::System
        && request
            .command
            .first()
            .is_some_and(|c| c.ends_with("ever-backup-helper"))
        && request.command.get(1).map(String::as_str) == Some("dump");
    if !helper {
        return None;
    }
    let stdin = request
        .stdin
        .as_ref()
        .map(|s| s.0.clone())
        .unwrap_or_default();
    let started = now_ms();
    let outcome = tokio::task::spawn_blocking(move || ever_one_backup_helper::fake::dump(&stdin))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let (state, exit, reason, tail) = match outcome {
        Ok(line) => (RunState::Succeeded, 0, RunReason::Completed, line),
        Err(why) => (RunState::Failed, 1, RunReason::Failed, why),
    };
    Some(RunStatus {
        state,
        exit_code: Some(exit),
        reason: Some(reason),
        started_at_ms: Some(started),
        ended_at_ms: Some(now_ms()),
        placement: Some("fake".into()),
        tail: Some(tail),
    })
}

/// What the fake makes of a command: `sleep …` runs until it is canceled; `sh -c "exit N"` ends
/// with N; `oom` is killed for its memory (137); `echo …` prints its arguments; anything else
/// ends with 0.
fn fake_outcome(command: &[String], now_ms: i64) -> RunStatus {
    let ended = |exit: i32, reason: RunReason, tail: Option<String>| {
        let state = match reason {
            RunReason::Completed => RunState::Succeeded,
            _ => RunState::Failed,
        };
        RunStatus {
            state,
            exit_code: Some(exit),
            reason: Some(reason),
            started_at_ms: Some(now_ms),
            ended_at_ms: Some(now_ms),
            placement: Some("fake".into()),
            tail,
        }
    };
    match command.first().map(String::as_str) {
        Some("sleep") => RunStatus {
            state: RunState::Running,
            started_at_ms: Some(now_ms),
            placement: Some("fake".into()),
            ..RunStatus::default()
        },
        Some("oom") => ended(137, RunReason::Oom, None),
        Some("echo") => ended(0, RunReason::Completed, Some(command[1..].join(" "))),
        Some("sh") if command.get(1).map(String::as_str) == Some("-c") => {
            let code = command
                .get(2)
                .and_then(|c| c.trim().strip_prefix("exit "))
                .and_then(|n| n.trim().parse::<i32>().ok())
                .unwrap_or(0);
            if code == 0 {
                ended(0, RunReason::Completed, None)
            } else {
                ended(code, RunReason::Failed, None)
            }
        }
        _ => ended(0, RunReason::Completed, None),
    }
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

impl TargetState {
    /// A number in `0..1_000_000`, from a generator seeded per target (so a run repeats).
    fn draw(&mut self, seed: u64) -> u64 {
        let mut x = self.rng.unwrap_or(seed | 1);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = Some(x);
        x % 1_000_000
    }

    fn remember(&mut self, key: &IdempotencyKey, applied: Applied) {
        if self.applied_order.len() >= KEYS_KEPT
            && let Some(oldest) = self.applied_order.pop_front()
        {
            self.applied.remove(&oldest);
        }
        self.applied_order.push_back(key.as_str().to_owned());
        self.applied.insert(key.as_str().to_owned(), applied);
    }
}

/// What the profile does to a call that is let through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// The call takes effect and its answer is lost.
    LoseAnswer,
}

fn subject_key(subject: &Subject) -> String {
    format!("{}/{}", subject.workspace, subject.key())
}

fn seed_of(target: &TargetRow) -> u64 {
    target
        .config
        .get("seed")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            // FNV-1a over the id: a stable seed per target.
            target.id.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
        })
}

/// The fake's own capabilities: everything an adapter of the base set can claim.
fn full_capabilities() -> Capabilities {
    Capabilities {
        arch: vec!["x86_64".into(), "arm64".into()],
        protocols: Protocols {
            tcp: true,
            udp: true,
            http: true,
        },
        public_ingress: true,
        volumes: VolumeSupport::Network,
        max_replicas: Some(100),
        exec: true,
        logs: true,
        metrics: true,
        regions: vec!["local".into()],
        volume_drivers: vec!["fake".into()],
        volume_io_limits: true,
        volume_encryption: true,
        bind_mounts: true,
        storage_classes: vec!["standard".into(), "shared".into()],
        rwx_classes: vec!["shared".into()],
        volume_snapshots: true,
        volume_expansion: true,
        jobs_one_off: true,
        // Runs inside a ready replica (spec 040 decision 16).
        jobs_exec_mode: true,
        // Host tasks: commands on the server itself (spec 040 decision 27).
        jobs_host_tasks: true,
        ..Capabilities::default()
    }
}

/// The in-memory target. Clones share one state.
#[derive(Clone, Default)]
pub struct WorkloadFake {
    inner: Arc<Mutex<BTreeMap<String, TargetState>>>,
}

impl std::fmt::Debug for WorkloadFake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadFake").finish_non_exhaustive()
    }
}

/// The fake this process registers (when `deploy-fake` is enabled): tests reach the same state
/// the server acts on, by target id.
#[must_use]
pub fn shared() -> WorkloadFake {
    static SHARED: OnceLock<WorkloadFake> = OnceLock::new();
    SHARED.get_or_init(WorkloadFake::new).clone()
}

impl WorkloadFake {
    /// A fake with no state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, TargetState>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The runs a target started, oldest key first (spec 040): what a test checks behind the
    /// contract.
    #[must_use]
    pub fn runs(&self, target: &str) -> Vec<FakeRun> {
        self.lock()
            .get(target)
            .map(|s| s.runs.values().cloned().collect())
            .unwrap_or_default()
    }

    /// The jobs of `resource` a target was last told are suspended (spec 040), if it was told.
    #[must_use]
    pub fn suspended(&self, target: &str, resource: &str) -> Option<Vec<String>> {
        self.lock()
            .get(target)
            .and_then(|s| s.suspended.get(resource).cloned())
    }

    /// The server tasks run on `target`, in order, each once per key (spec 040 decision 26).
    #[must_use]
    pub fn server_tasks(&self, target: &str) -> Vec<String> {
        self.lock()
            .get(target)
            .map(|s| s.server_tasks.iter().map(|(_, t)| t.clone()).collect())
            .unwrap_or_default()
    }

    /// Makes the server task `task` on `target` fail with `why` from now on (`None`: succeed).
    pub fn fail_server_task(&self, target: &str, task: &str, why: Option<&str>) {
        let mut all = self.lock();
        let failing = &mut all.entry(target.to_owned()).or_default().failing_tasks;
        match why {
            Some(why) => {
                failing.insert(task.to_owned(), why.to_owned());
            }
            None => {
                failing.remove(task);
            }
        }
    }

    /// Sets a target's profile, whatever its `config` says.
    pub fn set_profile(&self, target: &str, profile: Profile) {
        let mut all = self.lock();
        let state = all.entry(target.to_owned()).or_default();
        state.profile = Some(profile);
        state.partition_until = None;
    }

    /// Cuts a target off (every call answers `Unreachable`) or connects it again. What it runs is
    /// kept.
    pub fn set_reachable(&self, target: &str, reachable: bool) {
        self.lock()
            .entry(target.to_owned())
            .or_default()
            .unreachable = !reachable;
    }

    /// What a target was asked and what it changed.
    #[must_use]
    pub fn effects(&self, target: &str) -> Effects {
        self.lock()
            .get(target)
            .map(|s| s.effects)
            .unwrap_or_default()
    }

    /// The image digest answering for `process` right now: the new definition once it is ready,
    /// else the previous one while a replace is in progress, else nothing.
    #[must_use]
    pub fn serving(&self, target: &str, subject: &Subject, process: &str) -> Option<String> {
        let all = self.lock();
        let p = all
            .get(target)?
            .subjects
            .get(&subject_key(subject))?
            .procs
            .get(process)?;
        if p.ready > 0 {
            Some(p.now.spec.image.digest.clone())
        } else {
            p.previous.as_ref().map(|d| d.spec.image.digest.clone())
        }
    }

    /// Forgets everything about a target.
    pub fn forget(&self, target: &str) {
        self.lock().remove(target);
    }

    fn profile(&self, target: &TargetRow) -> Profile {
        self.lock()
            .get(&target.id)
            .and_then(|s| s.profile)
            .unwrap_or_else(|| Profile::from_config(&target.config))
    }

    /// Applies the profile to one call: an error to answer with, or how the call goes on.
    async fn gate(&self, target: &TargetRow, mutating: bool) -> Result<Fault, TargetError> {
        let profile = self.profile(target);
        if matches!(profile, Profile::Slow) {
            tokio::time::sleep(Profile::SLOW_LATENCY).await;
        }
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        if state.unreachable {
            state.effects.faults += 1;
            return Err(TargetError::Unreachable("the target is cut off".into()));
        }
        if let Profile::Partition(duration) = profile {
            let until = *state
                .partition_until
                .get_or_insert_with(|| Instant::now() + duration);
            if Instant::now() < until {
                state.effects.faults += 1;
                return Err(TargetError::Unreachable("the target is partitioned".into()));
            }
        }
        if let Profile::Flaky(p) = profile {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "p is clamped to 0..=0.9, so the product is in 0..=900000"
            )]
            let threshold = (p.clamp(0.0, 0.9) * 1_000_000.0) as u64;
            let seed = seed_of(target);
            if state.draw(seed) < threshold {
                state.effects.faults += 1;
                if mutating && state.draw(seed) < 500_000 {
                    return Ok(Fault::LoseAnswer);
                }
                return Err(TargetError::Transient("injected failure".into()));
            }
        }
        Ok(Fault::None)
    }
}

#[async_trait]
impl WorkloadTarget for WorkloadFake {
    fn kind(&self) -> TargetKind {
        TargetKind::Fake
    }

    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        match target.config.get("capabilities") {
            // A document that does not parse claims nothing: a typo never reads as a capability.
            Some(stated) => Capabilities::parse(stated).unwrap_or_default(),
            None => full_capabilities(),
        }
    }

    async fn plan(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        self.gate(target, false).await?;
        if let Some(problem) = desired.problems().first() {
            return Err(TargetError::Invalid(format!(
                "{}: {}",
                problem.pointer, problem.message
            )));
        }
        if let Some(max) = self.capabilities(target).max_replicas
            && let Some(over) = desired.processes.iter().find(|p| p.replicas > max)
        {
            return Err(TargetError::Invalid(format!(
                "process `{}` asks for {} replicas; this target runs at most {max}",
                over.name, over.replicas
            )));
        }
        if let Some(unmet) = ever_one_deploy_api::volume_target::placement_problems(
            TargetKind::Fake,
            &self.capabilities(target),
            desired,
        )
        .first()
        {
            return Err(TargetError::Invalid(format!(
                "{}: {}",
                unmet.capability, unmet.message
            )));
        }
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        if let Some(why) = volumes::shrinks(state, &observed.subject, desired) {
            return Err(TargetError::Invalid(why));
        }
        state.effects.plans += 1;
        drop(all);
        Ok(Plan::diff(desired, observed))
    }

    async fn apply(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        crate::called(&plan.subject.workspace.to_string());
        let fault = self.gate(target, true).await?;
        let profile = self.profile(target);
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        state.effects.applies += 1;
        if let Some(done) = state.applied.get(key.as_str()) {
            state.effects.replays += 1;
            return Ok(Applied {
                changed: done.changed.clone(),
                replayed: true,
            });
        }

        // An apply reconciles: the lines carried out are those from what the target holds now to
        // `plan.desired`, whatever the plan's own lines say (it may be older than the target's
        // state, and a retry finds some of the changes already made).
        let stored = state
            .subjects
            .entry(subject_key(&plan.subject))
            .or_default();
        let now = Plan::diff(&plan.desired, &stored.observed(&plan.subject));
        let lines: Vec<(Part, &Change)> = now
            .processes
            .iter()
            .map(|c| (Part::Process, c))
            .chain(now.routes.iter().map(|c| (Part::Route, c)))
            .chain(now.volumes.iter().map(|c| (Part::Volume, c)))
            .filter(|(_, c)| c.action != PlanAction::Noop)
            .collect();
        let earlier = state.in_flight.remove(key.as_str());
        let crash = matches!(profile, Profile::CrashMidApply) && earlier.is_none();
        let until = if crash {
            lines.len().div_ceil(2)
        } else {
            lines.len()
        };
        let mut changed = earlier.unwrap_or_default();
        for (part, change) in &lines[..until] {
            if stored.apply_line(
                &mut state.effects,
                &plan.desired,
                *part,
                change,
                profile.ticks(),
            ) && !changed.contains(&change.name)
            {
                changed.push(change.name.clone());
            }
        }
        if crash {
            state.effects.faults += 1;
            state.in_flight.insert(key.as_str().to_owned(), changed);
            return Err(TargetError::Transient("crashed mid-apply".into()));
        }
        stored.applied = Some(plan.desired.clone());
        stored.subject = Some(plan.subject.clone());
        volumes::provision(state, &plan.subject, &plan.desired);
        let applied = Applied {
            changed,
            replayed: false,
        };
        state.remember(&key, applied.clone());
        if fault == Fault::LoseAnswer {
            return Err(TargetError::Transient("the answer was lost".into()));
        }
        Ok(applied)
    }

    async fn observe(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        self.gate(target, false).await?;
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        state.effects.observes += 1;
        Ok(match state.subjects.get_mut(&subject_key(subject)) {
            Some(stored) => {
                stored.tick();
                stored.observed(subject)
            }
            None => Observed::absent(subject.clone()),
        })
    }

    async fn http_call(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        port: &str,
        request: HttpRequest,
    ) -> Result<HttpResponse, TargetError> {
        self.gate(target, false).await?;
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        let Some(p) = state
            .subjects
            .get(&subject_key(subject))
            .and_then(|stored| stored.procs.get(process))
        else {
            return Err(TargetError::Invalid(format!("`{process}` does not run")));
        };
        if !p.now.spec.ports.iter().any(|q| q.name == port) {
            return Err(TargetError::Invalid(format!(
                "`{process}` has no port `{port}`"
            )));
        }
        let (status, body) = if p.ready == 0 {
            (503, "not ready".to_owned())
        } else if p.now.behavior() == conformance::SMOKE_FAILS {
            (500, "the fake answers 500".to_owned())
        } else {
            (200, format!("ok {} {}", request.method, request.path))
        };
        Ok(HttpResponse {
            status,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: body.into_bytes(),
        })
    }

    async fn logs(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        if !self.capabilities(target).logs {
            return Err(TargetError::unsupported("logs"));
        }
        self.gate(target, false).await?;
        let after = match &query.after {
            Some(cursor) => Some(cursor.parse::<u64>().map_err(|_| {
                TargetError::Invalid("`after` is not a cursor this target handed out".into())
            })?),
            None => None,
        };
        let limit = usize::try_from(query.effective_limit()).unwrap_or(usize::MAX);
        let follow = query.follow;
        let tail = query.tail;
        let me = self.clone();
        let target_id = target.id.clone();
        let key = subject_key(subject);
        // A read: the lines asked for, and the cursor of the newest line the workload has.
        let read = move |after: Option<u64>, tail: Option<u32>| -> Option<(Vec<LogLine>, u64)> {
            let all = me.lock();
            let stored = all.get(&target_id)?.subjects.get(&key)?;
            let newest = stored
                .logs
                .back()
                .and_then(|l| l.cursor.parse::<u64>().ok())
                .unwrap_or(0);
            let mut lines: Vec<LogLine> = stored
                .logs
                .iter()
                .filter(|l| query.process.as_ref().is_none_or(|p| *p == l.process))
                .filter(|l| query.replica.is_none_or(|r| r == l.replica))
                .filter(|l| after.is_none_or(|a| l.cursor.parse::<u64>().is_ok_and(|c| c > a)))
                .cloned()
                .collect();
            if let (None, Some(tail)) = (after, tail) {
                let tail = usize::try_from(tail).unwrap_or(usize::MAX);
                if lines.len() > tail {
                    lines.drain(..lines.len() - tail);
                }
            }
            Some((lines, newest))
        };
        // The first read happens now, so "from the end" means the end at the moment of the call,
        // not whenever the sending task first runs.
        let mut pending = read(after, tail);
        let (tx, stream) = LogStream::channel();
        tokio::spawn(async move {
            let mut sent = 0usize;
            let mut last = after;
            loop {
                // A subject that is gone ends the stream.
                let Some((lines, newest)) = pending.take() else {
                    return;
                };
                for line in lines {
                    if sent >= limit {
                        return;
                    }
                    if tx.send(Ok(line)).await.is_err() {
                        return;
                    }
                    sent += 1;
                }
                if !follow || sent >= limit {
                    return;
                }
                // Following continues after everything that was there at this read, whether it
                // was sent or left out by `tail`.
                last = Some(last.unwrap_or(0).max(newest));
                tokio::time::sleep(Duration::from_millis(10)).await;
                if tx.is_closed() {
                    return;
                }
                pending = read(last, None);
            }
        });
        Ok(stream)
    }

    async fn exec(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        if !self.capabilities(target).exec {
            return Err(TargetError::unsupported("exec"));
        }
        if request.mode != ExecMode::Exec || request.rendezvous.is_some() {
            return Err(TargetError::unsupported("exec modes other than `exec`"));
        }
        self.gate(target, false).await?;
        let env = self
            .lock()
            .get(&target.id)
            .and_then(|s| s.subjects.get(&subject_key(subject)))
            .and_then(|s| s.procs.get(&request.process))
            .filter(|p| p.ready > 0)
            .map(|p| {
                // Values only: a secret reference is never resolved here.
                p.now
                    .spec
                    .env
                    .iter()
                    .filter_map(|e| e.value.clone().map(|v| (e.name.clone(), v)))
                    .collect::<Vec<_>>()
            });
        let Some(env) = env else {
            return Err(TargetError::Invalid(format!(
                "process `{}` has no running replica",
                request.process
            )));
        };
        let (session, peer) = ExecSession::pair();
        tokio::spawn(run_command(request.command, env, peer));
        Ok(session)
    }

    async fn run(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: RunRequest,
        key: IdempotencyKey,
    ) -> Result<RunHandle, TargetError> {
        if !self.capabilities(target).jobs_one_off {
            return Err(TargetError::unsupported("run"));
        }
        if request.mode == JobMode::Exec && !self.capabilities(target).jobs_exec_mode {
            return Err(TargetError::unsupported("a run inside a replica"));
        }
        if request.host_as.is_some() && !self.capabilities(target).jobs_host_tasks {
            return Err(TargetError::unsupported("a host task"));
        }
        let problems = request.problems();
        if !problems.is_empty() {
            return Err(TargetError::Invalid(problems.join("; ")));
        }
        self.gate(target, true).await?;
        let handle = RunHandle {
            run_key: key.as_str().to_owned(),
            target_ref: Some(format!("fake-run-{}", key.as_str())),
        };
        let known = self
            .lock()
            .get(&target.id)
            .is_some_and(|s| s.runs.contains_key(key.as_str()));
        if known {
            return Ok(handle);
        }
        // A backup's system run (spec 036 / H15): the helper's fake dump, for real, against the
        // plan's presigned URLs.
        let dumped = helper_dump(&request).await;
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        if state.runs.contains_key(key.as_str()) {
            return Ok(handle);
        }
        let mut ready = false;
        let template = match (&request.process, &request.image) {
            (Some(process), _) => {
                let proc = state
                    .subjects
                    .get(&subject_key(subject))
                    .and_then(|s| s.procs.get(process));
                let Some(proc) = proc else {
                    return Err(TargetError::Invalid(format!(
                        "process `{process}` is not deployed here"
                    )));
                };
                ready = proc.ready > 0;
                process.clone()
            }
            (None, Some(image)) => image.clone(),
            // A host task runs on the server itself (spec 040 decision 27).
            (None, None) => request
                .host_as
                .as_ref()
                .map(|user| format!("host:{user}"))
                .unwrap_or_default(),
        };
        state.runs.insert(
            key.as_str().to_owned(),
            FakeRun {
                subject: subject_key(subject),
                kind: request.kind,
                command: request.command.clone(),
                template,
                stdin_bytes: request.stdin.as_ref().map_or(0, |s| s.0.len()),
                env_names: request.env.iter().map(|e| e.name.clone()).collect(),
                // Inside a replica (spec 040 decision 16), as a node runs it: none ready, it
                // fails to start.
                status: if let Some(dumped) = dumped {
                    dumped
                } else if request.mode == JobMode::Exec && !ready {
                    RunStatus {
                        state: RunState::Failed,
                        reason: Some(RunReason::StartError),
                        ended_at_ms: Some(now_ms()),
                        tail: Some(format!(
                            "no replica of `{}` is ready",
                            request.process.as_deref().unwrap_or_default()
                        )),
                        ..RunStatus::default()
                    }
                } else {
                    fake_outcome(&request.command, now_ms())
                },
                exec: request.mode == JobMode::Exec,
                host_as: request.host_as.clone(),
            },
        );
        Ok(handle)
    }

    async fn run_status(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        _subject: &Subject,
        run: &RunHandle,
    ) -> Result<RunStatus, TargetError> {
        if !self.capabilities(target).jobs_one_off {
            return Err(TargetError::unsupported("run_status"));
        }
        self.gate(target, false).await?;
        self.lock()
            .get(&target.id)
            .and_then(|s| s.runs.get(&run.run_key))
            .map(|r| r.status.clone())
            .ok_or_else(|| TargetError::Invalid(format!("no run `{}`", run.run_key)))
    }

    async fn suspend_jobs(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        suspended: &[String],
    ) -> Result<(), TargetError> {
        self.gate(target, true).await?;
        self.lock()
            .entry(target.id.clone())
            .or_default()
            .suspended
            .insert(subject.resource.clone(), suspended.to_vec());
        Ok(())
    }

    async fn server_task(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        task: ever_one_deploy_api::workload_target::ServerTask,
        key: IdempotencyKey,
    ) -> Result<ever_one_deploy_api::workload_target::ServerTaskOutcome, TargetError> {
        use ever_one_deploy_api::workload_target::{ServerTask, ServerTaskOutcome};
        self.gate(target, true).await?;
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        if !state.server_tasks.iter().any(|(k, _)| k == key.as_str()) {
            state
                .server_tasks
                .push((key.as_str().to_owned(), task.as_str().to_owned()));
        }
        if let Some(why) = state.failing_tasks.get(task.as_str()) {
            return Ok(ServerTaskOutcome {
                succeeded: false,
                skipped: false,
                summary: why.clone(),
                tail: None,
            });
        }
        Ok(ServerTaskOutcome {
            succeeded: true,
            skipped: false,
            summary: match task {
                ServerTask::EnginePrune => "removed 0 images".into(),
                ServerTask::OsUpdatesCheck => "0 updates pending, 0 of them security".into(),
            },
            tail: None,
        })
    }

    async fn run_cancel(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        _subject: &Subject,
        run: &RunHandle,
        _key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        if !self.capabilities(target).jobs_one_off {
            return Err(TargetError::unsupported("run_cancel"));
        }
        self.gate(target, true).await?;
        let mut all = self.lock();
        let Some(found) = all
            .get_mut(&target.id)
            .and_then(|s| s.runs.get_mut(&run.run_key))
        else {
            return Err(TargetError::Invalid(format!("no run `{}`", run.run_key)));
        };
        if !found.status.state.ended() {
            let now = now_ms();
            found.status.state = RunState::Canceled;
            found.status.reason = Some(RunReason::Killed);
            found.status.exit_code = Some(137);
            found.status.ended_at_ms = Some(now);
        }
        Ok(())
    }

    async fn metrics(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        if !self.capabilities(target).metrics {
            return Err(TargetError::unsupported("metrics"));
        }
        self.gate(target, false).await?;
        let to = query
            .to_unix
            .unwrap_or_else(|| time::OffsetDateTime::now_utc().unix_timestamp());
        let step = i64::from(query.step_seconds.unwrap_or(60).max(1));
        let from = query
            .from_unix
            .unwrap_or_else(|| to.saturating_sub(5 * step))
            .min(to);
        let wanted = |name: &str| query.names.is_empty() || query.names.iter().any(|n| n == name);
        let all = self.lock();
        let Some(stored) = all
            .get(&target.id)
            .and_then(|s| s.subjects.get(&subject_key(subject)))
        else {
            return Ok(MetricSeries::default());
        };
        let mut series = Vec::new();
        for (name, p) in &stored.procs {
            if query.process.as_ref().is_some_and(|q| q != name) {
                continue;
            }
            let ready = f64::from(p.ready);
            for (metric, unit, value) in [
                (conformance::METRIC_CPU, "millicores", 10.0 * ready),
                (conformance::METRIC_MEMORY, "bytes", 33_554_432.0 * ready),
            ] {
                if !wanted(metric) {
                    continue;
                }
                let mut points = Vec::new();
                let mut at = from;
                while at <= to && points.len() < 1000 {
                    points.push(MetricPoint { at_unix: at, value });
                    let Some(next) = at.checked_add(step) else {
                        break;
                    };
                    at = next;
                }
                series.push(Series {
                    name: metric.to_owned(),
                    process: name.clone(),
                    replica: None,
                    unit: unit.to_owned(),
                    points,
                });
            }
        }
        Ok(MetricSeries { series })
    }

    async fn destroy(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        crate::called(&subject.workspace.to_string());
        let fault = self.gate(target, true).await?;
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        state.effects.destroys += 1;
        if !state.destroyed.contains(key.as_str()) {
            if let Some(stored) = state.subjects.remove(&subject_key(subject)) {
                let parts = stored.procs.len() + stored.routes.len() + stored.volumes.len();
                state.effects.deleted += u64::try_from(parts).unwrap_or(u64::MAX);
            }
            if state.destroyed.len() >= KEYS_KEPT {
                state.destroyed.clear();
            }
            state.destroyed.insert(key.as_str().to_owned());
        }
        if fault == Fault::LoseAnswer {
            return Err(TargetError::Transient("the answer was lost".into()));
        }
        Ok(())
    }

    async fn export(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        self.gate(target, false).await?;
        let all = self.lock();
        let stored = all
            .get(&target.id)
            .and_then(|s| s.subjects.get(&subject_key(subject)))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| TargetError::Invalid("nothing of this workload runs here".into()))?;
        // What the target holds now: the workload last applied in full, with each process as it
        // is defined at this moment (an unfinished apply has changed some of them already).
        let mut workload = stored.applied.clone().unwrap_or_else(Workload::empty);
        let order: Vec<String> = workload.processes.iter().map(|p| p.name.clone()).collect();
        let mut processes: Vec<Process> = order
            .iter()
            .filter_map(|name| stored.procs.get(name))
            .map(|p| p.now.spec.clone())
            .collect();
        processes.extend(
            stored
                .procs
                .iter()
                .filter(|(name, _)| !order.contains(name))
                .map(|(_, p)| p.now.spec.clone()),
        );
        workload.processes = processes;
        Ok(ExportArtifacts {
            artifacts: vec![ExportArtifacts::workload_artifact(&workload)],
        })
    }
}

/// The commands the fake's processes know: `echo`, `cat`, `printenv`, `true`, `false`. Anything
/// else is not found (exit code 127), as in a shell.
async fn run_command(command: Vec<String>, env: Vec<(String, String)>, mut peer: ExecPeer) {
    let program = command.first().map_or("", String::as_str);
    let code = match program {
        "echo" => {
            let mut line = command[1..].join(" ").into_bytes();
            line.push(b'\n');
            if peer.output.send(ExecOutput::Stdout(line)).await.is_err() {
                return;
            }
            0
        }
        "cat" => {
            while let Some(input) = peer.input.recv().await {
                match input {
                    ExecInput::Stdin(bytes) => {
                        if peer.output.send(ExecOutput::Stdout(bytes)).await.is_err() {
                            return;
                        }
                    }
                    ExecInput::Resize { .. } => {}
                    ExecInput::Close => break,
                }
            }
            0
        }
        "printenv" => {
            let (text, code) = match command.get(1) {
                Some(name) => env
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or((String::new(), 1), |(_, v)| (format!("{v}\n"), 0)),
                None => (
                    env.iter().fold(String::new(), |mut out, (n, v)| {
                        let _ = writeln!(out, "{n}={v}");
                        out
                    }),
                    0,
                ),
            };
            if !text.is_empty()
                && peer
                    .output
                    .send(ExecOutput::Stdout(text.into_bytes()))
                    .await
                    .is_err()
            {
                return;
            }
            code
        }
        "fail" => {
            // Echoes what it reads to standard error, then fails: a command whose output holds
            // its input, as a database op's may (spec 035 / H14: the op runner's redactor).
            while let Some(input) = peer.input.recv().await {
                match input {
                    ExecInput::Stdin(bytes) => {
                        if peer.output.send(ExecOutput::Stderr(bytes)).await.is_err() {
                            return;
                        }
                    }
                    ExecInput::Resize { .. } => {}
                    ExecInput::Close => break,
                }
            }
            1
        }
        "true" => 0,
        "false" => 1,
        other => {
            let message = format!("{other}: not found\n").into_bytes();
            if peer.output.send(ExecOutput::Stderr(message)).await.is_err() {
                return;
            }
            127
        }
    };
    let _ = peer.output.send(ExecOutput::Exit(code)).await;
}

mod volumes;

#[cfg(test)]
mod tests;
