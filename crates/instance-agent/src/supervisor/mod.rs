//! The supervisor (IA §7–§9; spec 016 decisions 9–15): one actor owning the task loop. Everything
//! that happens reaches it as an [`Input`] — link frames, adapter events, `ever` tool calls, pre-tool
//! checks, relay and secrets events, timer ticks — and every state change is one SQLite transaction
//! holding the task row, the `task.state` outbox row, the meter event and the diary record, written
//! before anything is acted on.

mod attach;
mod down;
mod timers;
mod tools;
mod workspace;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_instance_proto::link::{
    Ack, Alert, Body, RuntimeFlags, TaskAssign, TaskState, UsageSample,
};
use ever_one_instance_proto::routes::{InstanceState, MeterReason, RuntimeKind};
use futures_util::StreamExt as _;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::adapters::{
    AdapterError, AdapterEvent, RunHandle, RunLimits, RuntimeAdapter, StopMode, TaskSpec, ToolBus,
    fingerprint,
};
use crate::config::Config;
use crate::diary::Diary;
use crate::health::Metrics;
use crate::launcher::Launcher;
use crate::link::{HelloState, LinkEvent, LinkHandle};
use crate::meter::Meter;
use crate::policy::{GateContext, ToolVerdict, sanitize_gate};
use crate::relay::{Relay, RelayEvent, RunRoute};
use crate::release::Release;
use crate::secrets::{McpLeases, SecretsEvent};
use crate::store::{Store, TaskRow};

/// Everything the supervisor reacts to.
#[derive(Debug)]
pub enum Input {
    /// The link.
    Link(LinkEvent),
    /// An adapter event of a run.
    Adapter {
        /// The run.
        run_id: String,
        /// What happened.
        event: AdapterEvent,
    },
    /// A run's harness accepted (or refused) the brief.
    Started {
        /// The task.
        task_id: String,
        /// The run.
        run_id: String,
        /// The handle, or why not.
        result: Result<RunHandle, String>,
    },
    /// A run's event stream ended.
    StreamEnded {
        /// The run.
        run_id: String,
    },
    /// Briefing finished.
    Briefed {
        /// The task.
        task_id: String,
        /// The workdir, or why not.
        result: Result<PathBuf, String>,
    },
    /// An `ever` tool call.
    Tool {
        /// The run that called.
        run_id: String,
        /// The tool.
        tool: String,
        /// Its input.
        args: Value,
        /// The answer.
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// A pre-tool check (Claude Code `PreToolUse`, `OpenHands` confirmations, `OpenClaw` tools).
    PreTool {
        /// The run.
        run_id: String,
        /// The tool.
        tool: String,
        /// Its input.
        input: Value,
        /// The verdict.
        reply: oneshot::Sender<ToolVerdict>,
    },
    /// The MCP environment of a server for a run (`mcp-exec`).
    McpEnv {
        /// The run.
        run_id: String,
        /// The server.
        server: String,
        /// The values and the declared command.
        reply: oneshot::Sender<Result<McpExec, String>>,
    },
    /// The relay.
    Relay(RelayEvent),
    /// The secrets loop.
    Secrets(SecretsEvent),
    /// An alert raised elsewhere in the process (`cert.expiring`, `release.install_failed`).
    Alert {
        /// The code.
        code: String,
        /// Details.
        detail: Value,
    },
    /// An `attach.sock` request (attach, detach, release).
    Session {
        /// The request.
        request: crate::sessions::SessionRequest,
        /// Who asks.
        peer: PeerKind,
        /// The answer.
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// The runtime's health check finished.
    RuntimeHealth {
        /// The runtime's version.
        version: String,
        /// Healthy.
        ok: bool,
    },
    /// A session's recording was uploaded (or not): its `detached` frame.
    SessionRecorded {
        /// The session.
        session_id: String,
        /// How long it lasted.
        duration_s: u64,
        /// The upload, when there was one.
        recording_key: Option<String>,
    },
    /// `watch <run>`: event lines go to `sink`.
    Watch {
        /// The run.
        run_id: String,
        /// Where the lines go.
        sink: mpsc::Sender<String>,
        /// Accepted or not.
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// A hook event of a run (activity).
    Activity {
        /// The run.
        run_id: String,
        /// The hook event.
        event: String,
    },
    /// A release finished installing (`upgrade_release`).
    Installed(Box<Result<Release, String>>),
    /// A workspace command finished (`export_workspace`, `restore_workspace` fetch; spec 019).
    WorkspaceDone {
        /// The command's nonce.
        nonce: String,
        /// The command.
        command: String,
        /// Its answer, or why not.
        outcome: Result<Value, ever_one_instance_proto::link::CommandError>,
    },
    /// The staging directories of a restore that a restart cut off were cleaned.
    WorkspaceCleaned {
        /// Gone, or not.
        ok: bool,
    },
    /// A status snapshot.
    Status(oneshot::Sender<Value>),
    /// Stop: runs stopped at a turn boundary, the last meter event written.
    Shutdown(oneshot::Sender<()>),
}

pub use attach::PeerKind;

/// The supervisor's address.
#[derive(Debug, Clone)]
pub struct SupervisorHandle {
    tx: mpsc::Sender<Input>,
}

#[async_trait::async_trait]
impl ToolBus for SupervisorHandle {
    async fn call(&self, run_id: &str, tool: &str, args: Value) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Input::Tool {
                run_id: run_id.to_owned(),
                tool: tool.to_owned(),
                args,
                reply,
            })
            .await
            .map_err(|_| "the supervisor is gone".to_owned())?;
        rx.await.map_err(|_| "the supervisor is gone".to_owned())?
    }

    async fn pre_tool(&self, run_id: &str, tool: &str, input: Value) -> ToolVerdict {
        SupervisorHandle::pre_tool(self, run_id, tool, input).await
    }
}

impl SupervisorHandle {
    /// Sends an input.
    pub async fn send(&self, input: Input) {
        let _ = self.tx.send(input).await;
    }

    /// The raw sender (link and relay forwarders).
    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<Input> {
        self.tx.clone()
    }

    /// A pre-tool verdict.
    pub async fn pre_tool(&self, run_id: &str, tool: &str, input: Value) -> ToolVerdict {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(Input::PreTool {
                run_id: run_id.to_owned(),
                tool: tool.to_owned(),
                input,
                reply,
            })
            .await
            .is_err()
        {
            return ToolVerdict::Deny("the supervisor is gone".into());
        }
        rx.await
            .unwrap_or_else(|_| ToolVerdict::Deny("the supervisor is gone".into()))
    }

    /// An MCP server's environment for a run.
    ///
    /// # Errors
    /// Not declared, not leased, or the supervisor is gone.
    pub async fn mcp_env(&self, run_id: &str, server: &str) -> Result<McpExec, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Input::McpEnv {
                run_id: run_id.to_owned(),
                server: server.to_owned(),
                reply,
            })
            .await
            .map_err(|_| "the supervisor is gone".to_owned())?;
        rx.await.map_err(|_| "the supervisor is gone".to_owned())?
    }

    /// A status snapshot (`status --json`, tests).
    pub async fn status(&self) -> Value {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Input::Status(reply)).await.is_err() {
            return Value::Null;
        }
        rx.await.unwrap_or(Value::Null)
    }

    /// Stops the supervisor cleanly.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Input::Shutdown(reply)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

/// What `mcp-exec` gets: the server's leased secrets and the command the release declares (it
/// runs that command, never one of its own arguments).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpExec {
    /// The environment additions (secrets of `tools/mcp.toml`).
    pub env: BTreeMap<String, String>,
    /// The declared command line.
    pub command: Vec<String>,
}

/// Runs the supervisor knows about (the IPC sockets bind callers to them).
#[derive(Debug, Default)]
pub struct RunRegistry {
    runs: Mutex<HashMap<String, (String, Option<u32>)>>,
}

impl RunRegistry {
    /// Registers a run of `task_id`.
    pub fn open(&self, run_id: &str, task_id: &str) {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run_id.to_owned(), (task_id.to_owned(), None));
    }

    /// Its harness pid.
    pub fn set_pid(&self, run_id: &str, pid: Option<u32>) {
        if let Some(r) = self
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(run_id)
        {
            r.1 = pid;
        }
    }

    /// Forgets a run.
    pub fn close(&self, run_id: &str) {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id);
    }

    /// `(task, harness pid)` of a live run.
    #[must_use]
    pub fn get(&self, run_id: &str) -> Option<(String, Option<u32>)> {
        let runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        if run_id == crate::relay::OPENCLAW_ALIAS && !runs.contains_key(run_id) {
            // The one Gateway's MCP servers name no run: the single live run is theirs.
            let mut all = runs.values();
            return match (all.next(), all.next()) {
                (Some(r), None) => Some(r.clone()),
                _ => None,
            };
        }
        runs.get(run_id).cloned()
    }
}

/// Hooks into the rest of the process.
#[derive(Clone, Default)]
pub struct Hooks {
    /// `rotate`: a new key and certificate (`Some(nonce)`).
    pub rotate: Option<mpsc::Sender<Option<String>>>,
    /// `rotate`: revoke the bao-edge token and log in again.
    pub bao_relogin: Option<Arc<Notify>>,
    /// `log_level`.
    pub log_level: Option<LogLevelHook>,
    /// `upgrade_release`: install a pinned release.
    pub install: Option<InstallHook>,
}

/// Sets the log level (`instance.command log_level`).
pub type LogLevelHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Installs a pinned release (`instance.command upgrade_release`).
pub type InstallHook = Arc<
    dyn Fn(
            crate::config::ReleaseConfig,
        ) -> futures_util::future::BoxFuture<'static, anyhow::Result<Release>>
        + Send
        + Sync,
>;

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks").finish_non_exhaustive()
    }
}

/// What the supervisor is built from.
pub struct Deps {
    /// The instance's configuration.
    pub config: Config,
    /// The state database.
    pub store: Store,
    /// The link.
    pub link: LinkHandle,
    /// The `hello` state the link sends.
    pub hello: watch::Sender<HelloState>,
    /// Adapters by runtime.
    pub adapters: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>>,
    /// The runtime this instance runs (the release's).
    pub runtime: RuntimeKind,
    /// The installed release (none: no intake, `release.install_failed`).
    pub release: Option<Release>,
    /// The relay.
    pub relay: Arc<Relay>,
    /// MCP secret leases.
    pub leases: Option<Arc<McpLeases>>,
    /// Starts briefing's commands as the harness user.
    pub launcher: Arc<dyn Launcher>,
    /// The controller's enrollment-response key (verifies `config.update`).
    pub enroll_key: Option<Vec<u8>>,
    /// Intake waits for bao-edge (false when no bao-edge is configured).
    pub secrets_required: bool,
    /// Wakes the meter replay.
    pub meter_wake: Arc<Notify>,
    /// Meter events the controller rejected.
    pub meter_rejected: Arc<AtomicU64>,
    /// Metrics.
    pub metrics: Arc<Metrics>,
    /// Live runs (IPC binding).
    pub runs: Arc<RunRegistry>,
    /// Hooks.
    pub hooks: Hooks,
    /// Operator sessions (tmux), when the machine has them.
    pub sessions: Option<Arc<crate::sessions::Sessions>>,
    /// Uploads (session recordings).
    pub uploader: Option<Arc<dyn crate::sessions::Uploader>>,
    /// Workspace export and restore (spec 019), when the machine has export roots.
    pub archive: Option<Arc<crate::export::Archive>>,
    /// The tick (1 s; tests may shorten).
    pub tick: Duration,
    /// Divides every timer of IA §7.3 / §9 / §10 (1 in production; the integration tests run the loop
    /// fast, since sqlx's SQLite worker threads defeat tokio's paused clock).
    pub time_scale: u32,
    /// This process's boot id (the link's `hello` and every meter event).
    pub boot_id: String,
}

/// The supervisor's view of one active task beyond its row.
#[derive(Debug)]
struct Live {
    assign: TaskAssign,
    gate: GateContext,
    workdir: Option<PathBuf>,
    run_id: Option<String>,
    run_started: Option<Instant>,
    last_activity: Instant,
    last_activity_mono: u64,
    last_progress: Instant,
    stuck_alerted: bool,
    in_flight: u32,
    working_since: Option<Instant>,
    after_turn: Option<(String, String)>,
    after_turn_deadline: Option<Instant>,
    retry_at: Option<Instant>,
    briefing_since: Option<Instant>,
    briefing_failures: u32,
    progress_sent: Option<Instant>,
    stopping: bool,
    next: Option<Next>,
    pending_messages: Vec<String>,
    /// Messages a live run took for its next turn boundary, with the turn they came in: kept
    /// until a later turn starts, queued for the resume if the run ends first.
    unconfirmed: Vec<(u32, String)>,
    last_error: Option<(u64, bool, String)>,
    crashes: Vec<Instant>,
    turn: u32,
    /// Failures in a row (retries count from these, not from attempts).
    failures: u32,
    /// The current run has begun its working period (its first turn or tool call).
    began: bool,
    files_changed: u32,
    commits: u32,
}

/// What follows a stop.
#[derive(Debug, Clone)]
enum Next {
    /// Start again with resume and these messages.
    Resume(Vec<String>),
    /// Start fresh.
    Fresh,
}

/// Pause bookkeeping.
#[derive(Debug, Clone)]
struct Paused {
    ack_ids: Vec<String>,
}

/// The supervisor.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent intake conditions"
)]
pub struct Supervisor {
    d: Deps,
    tx: mpsc::Sender<Input>,
    meter: Meter,
    diary: Diary,
    tasks: BTreeMap<String, TaskRow>,
    live: HashMap<String, Live>,
    run_index: HashMap<String, String>,
    gate: GateContext,
    flags: RuntimeFlags,
    paused: Option<Paused>,
    draining: bool,
    lease_ok: bool,
    offline_since: Option<Instant>,
    offline_handled: bool,
    clock_blocked: bool,
    skew_alerted: bool,
    last_heartbeat: Instant,
    last_health: Instant,
    last_diary: Instant,
    last_trim: Instant,
    usage_buf: Vec<UsageSample>,
    last_usage_flush: Instant,
    spool_pressure: bool,
    pending_upgrade: Option<crate::config::ReleaseConfig>,
    upgrading: bool,
    last_down_id: Option<String>,
    shutting_down: bool,
    mcp_served: std::collections::HashSet<(String, String)>,
    ready_pending: Option<BTreeMap<String, u64>>,
    config_version: u64,
    outbox_depth: u64,
    runtime_version: String,
    open_sessions: HashMap<String, attach::OpenSession>,
    /// Runs an operator took over (run → task): `attach --release` names them after they stopped.
    taken_over: HashMap<String, String>,
    runtime_unhealthy: bool,
    /// A runtime health check is running (off the loop: probes can take a while).
    health_pending: bool,
    /// That check began before the runtime refused a task: its answer is from before, so it does not
    /// make the runtime healthy again.
    health_outdated: bool,
    watchers: HashMap<String, Vec<mpsc::Sender<String>>>,
    /// The `archive` item's recipient, once read from the secrets edge.
    archive_recipient: Option<String>,
    /// The workspace command running (one at a time).
    workspace_busy: Option<String>,
}

/// Task states that still count.
fn terminal(state: &str) -> bool {
    matches!(state, "done" | "failed" | "cancelled")
}

/// IA §7.2's transitions (plus the operator's `complete_task` / `fail_task` / `cancel`, which
/// [`Supervisor::transition`] forces).
fn allowed(from: &str, to: &str) -> bool {
    match (from, to) {
        ("new", "queued")
        | ("queued", "briefing")
        | ("briefing", "working" | "failed" | "queued")
        | ("working", "waiting_client" | "waiting_operator" | "review" | "done")
        | ("waiting_client" | "waiting_operator" | "review", "working")
        | ("review", "done")
        | ("waiting_client", "waiting_operator") => true,
        (f, "cancelled" | "failed") => !terminal(f) && f != "new",
        _ => false,
    }
}

fn priority(p: &str) -> i64 {
    match p {
        "urgent" => 0,
        "low" => 2,
        _ => 1,
    }
}

fn severity_of(code: &str) -> &'static str {
    match code {
        "budget.80" | "runtime.crash" | "command.unsupported" => "info",
        "policy.forbidden_attempt"
        | "runtime.unhealthy"
        | "secrets.lease_failed"
        | "cert.expiring"
        | "release.install_failed"
        | "workspace.cleanup_failed"
        | "disk.critical" => "high",
        _ => "warning",
    }
}

impl Supervisor {
    /// Builds the supervisor and its handle; call [`Supervisor::run`] to start it.
    ///
    /// # Errors
    /// The state database cannot be read.
    pub async fn new(d: Deps) -> anyhow::Result<(Self, SupervisorHandle, mpsc::Receiver<Input>)> {
        let (tx, rx) = mpsc::channel(1024);
        let release_label = d
            .release
            .as_ref()
            .map_or_else(|| d.config.release.label(), |r| r.label.clone());
        let meter = Meter::with_boot(
            &d.config.instance_id,
            &release_label,
            d.runtime,
            d.boot_id.clone(),
        );
        let now = OffsetDateTime::now_utc();
        let diary = match d.store.diary(&crate::diary::hour_key(now)).await? {
            Some((record, _)) => match serde_json::from_str(&record) {
                Ok(r) => Diary::resume(r, now, InstanceState::Ready),
                Err(_) => Diary::new(
                    &d.config.instance_id,
                    &release_label,
                    now,
                    InstanceState::Ready,
                ),
            },
            None => Diary::new(
                &d.config.instance_id,
                &release_label,
                now,
                InstanceState::Ready,
            ),
        };
        let (gate, dropped) = sanitize_gate(d.config.gate.clone());
        let gate = GateContext {
            managed: d.config.managed,
            gate_mode: d.config.gate_mode.clone(),
            gate,
        };
        let flags = d.config.runtime_flags;
        let lease_ok = !d.secrets_required;
        let t = Instant::now();
        let mut s = Self {
            d,
            tx: tx.clone(),
            meter,
            diary,
            tasks: BTreeMap::new(),
            live: HashMap::new(),
            run_index: HashMap::new(),
            gate,
            flags,
            paused: None,
            draining: false,
            lease_ok,
            offline_since: Some(t),
            offline_handled: false,
            clock_blocked: false,
            skew_alerted: false,
            last_heartbeat: t,
            last_health: t,
            last_diary: t,
            last_trim: t,
            usage_buf: Vec::new(),
            last_usage_flush: t,
            spool_pressure: false,
            pending_upgrade: None,
            upgrading: false,
            last_down_id: None,
            shutting_down: false,
            mcp_served: std::collections::HashSet::new(),
            ready_pending: None,
            config_version: 0,
            outbox_depth: 0,
            runtime_version: String::new(),
            open_sessions: HashMap::new(),
            taken_over: HashMap::new(),
            runtime_unhealthy: false,
            health_pending: false,
            health_outdated: false,
            watchers: HashMap::new(),
            archive_recipient: None,
            workspace_busy: None,
        };
        s.restore_config_update().await;
        s.recover_workspace().await?;
        if !dropped.is_empty() {
            s.alert(
                "policy.config_invalid",
                None,
                serde_json::json!({ "ignored_trusted_action_kinds": dropped }),
            )
            .await;
        }
        Ok((s, SupervisorHandle { tx }, rx))
    }

    /// The handle's sender (adapters, relay and secrets forwarders).
    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<Input> {
        self.tx.clone()
    }

    /// A timer's length under [`Deps::time_scale`].
    fn dur(&self, d: Duration) -> Duration {
        d / self.d.time_scale.max(1)
    }

    fn adapter(&self) -> Option<Arc<dyn RuntimeAdapter>> {
        self.d.adapters.get(&self.d.runtime).cloned()
    }

    fn release_label(&self) -> String {
        self.d
            .release
            .as_ref()
            .map_or_else(|| self.d.config.release.label(), |r| r.label.clone())
    }

    /// The activity state derived from the tasks (IA §8).
    fn derived(&self) -> InstanceState {
        let states = || self.tasks.values().map(|t| t.state.as_str());
        if states().any(|s| s == "working") {
            InstanceState::Working
        } else if states().any(|s| {
            matches!(
                s,
                "briefing" | "waiting_client" | "waiting_operator" | "review"
            )
        }) {
            InstanceState::Waiting
        } else {
            InstanceState::Ready
        }
    }

    fn update_hello(&self) {
        let release = self.d.release.as_ref().map(|r| r.label.clone());
        let state = self.meter.state;
        let last = self.last_down_id.clone();
        self.d.hello.send_modify(|h| {
            h.release.clone_from(&release);
            h.state = state;
            h.last_down_id.clone_from(&last);
        });
    }

    /// Recovers after a (re)start: the first meter event (`recovery`), runs to resume.
    async fn recover(&mut self) -> anyhow::Result<()> {
        for row in self.d.store.tasks_active().await? {
            let assign: TaskAssign = match serde_json::from_str(&row.assign) {
                Ok(a) => a,
                Err(error) => {
                    tracing::error!(%error, task = %row.task_id, "supervisor: an unreadable task");
                    continue;
                }
            };
            let mut live = self.new_live(assign);
            if let Some(text) = self.d.store.kv(&pending_key(&row.task_id)).await? {
                live.pending_messages = serde_json::from_str(&text).unwrap_or_default();
            }
            if row.state == "working"
                || row.state == "briefing"
                || (row.state == "waiting_client" && !live.pending_messages.is_empty())
            {
                // v0: a supervisor restart resumes the run (decision 20).
                live.retry_at = Some(Instant::now());
                live.briefing_since = (row.state == "briefing").then(Instant::now);
            }
            self.live.insert(row.task_id.clone(), live);
            self.tasks.insert(row.task_id.clone(), row);
        }
        let state = self.derived();
        let task = self.working_task();
        let event = self.meter.recovery(state, task);
        let mut tx = self.d.store.begin().await?;
        Store::spool_push(&mut tx, &event).await?;
        tx.commit().await?;
        self.d.meter_wake.notify_one();
        self.diary.on_state(OffsetDateTime::now_utc(), state);
        self.update_hello();
        Ok(())
    }

    fn working_task(&self) -> Option<String> {
        self.tasks
            .values()
            .find(|t| t.state == "working")
            .map(|t| t.task_id.clone())
    }

    fn new_live(&self, assign: TaskAssign) -> Live {
        let now = Instant::now();
        Live {
            assign,
            gate: self.gate.clone(),
            workdir: None,
            run_id: None,
            run_started: None,
            last_activity: now,
            last_activity_mono: self.meter.mono_ms(),
            last_progress: now,
            stuck_alerted: false,
            in_flight: 0,
            working_since: None,
            after_turn: None,
            after_turn_deadline: None,
            retry_at: None,
            briefing_since: None,
            briefing_failures: 0,
            progress_sent: None,
            stopping: false,
            next: None,
            pending_messages: Vec::new(),
            unconfirmed: Vec::new(),
            last_error: None,
            crashes: Vec::new(),
            turn: 0,
            failures: 0,
            began: false,
            files_changed: 0,
            commits: 0,
        }
    }

    /// Runs until shutdown.
    pub async fn run(mut self, mut rx: mpsc::Receiver<Input>) {
        if let Err(error) = self.recover().await {
            tracing::error!(error = %format!("{error:#}"), "supervisor: recovery");
        }
        let mut tick = tokio::time::interval(self.d.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                input = rx.recv() => {
                    let Some(input) = input else { break };
                    if let Input::Shutdown(reply) = input {
                        self.shutdown().await;
                        let _ = reply.send(());
                        break;
                    }
                    if let Err(error) = self.handle(input).await {
                        tracing::error!(error = %format!("{error:#}"), "supervisor");
                    }
                }
                _ = tick.tick() => {
                    if let Err(error) = self.on_tick().await {
                        tracing::error!(error = %format!("{error:#}"), "supervisor: tick");
                    }
                }
            }
            self.d.metrics.turned();
        }
    }

    async fn handle(&mut self, input: Input) -> anyhow::Result<()> {
        match input {
            Input::Link(event) => self.on_link(event).await?,
            Input::Adapter { run_id, event } => self.on_adapter(&run_id, event).await?,
            Input::Started {
                task_id,
                run_id,
                result,
            } => self.on_started(&task_id, &run_id, result).await?,
            Input::StreamEnded { run_id } => self.on_exit(&run_id, None).await?,
            Input::Briefed { task_id, result } => self.on_briefed(&task_id, result).await?,
            Input::Tool {
                run_id,
                tool,
                args,
                reply,
            } => {
                let answer = self.on_tool(&run_id, &tool, args).await;
                let _ = reply.send(answer);
            }
            Input::PreTool {
                run_id,
                tool,
                input,
                reply,
            } => {
                let verdict = self.on_pre_tool(&run_id, &tool, &input).await;
                let _ = reply.send(verdict);
            }
            Input::McpEnv {
                run_id,
                server,
                reply,
            } => self.on_mcp_env(&run_id, &server, reply),
            Input::Alert { code, detail } => self.alert(&code, None, detail).await,
            Input::Session {
                request,
                peer,
                reply,
            } => {
                let answer = self.on_session(request, peer).await;
                let _ = reply.send(answer);
            }
            Input::Watch {
                run_id,
                sink,
                reply,
            } => {
                let _ = reply.send(self.add_watcher(&run_id, sink));
            }
            Input::RuntimeHealth { version, ok } => {
                self.health_pending = false;
                let outdated = std::mem::take(&mut self.health_outdated);
                self.runtime_version = version;
                if self.runtime_unhealthy && ok && !outdated {
                    tracing::info!("the runtime is healthy again");
                    self.runtime_unhealthy = false;
                }
            }
            Input::SessionRecorded {
                session_id,
                duration_s,
                recording_key,
            } => {
                self.session_event(ever_one_instance_proto::link::SessionEvent::Detached {
                    session_id,
                    duration_s,
                    recording_key,
                })
                .await;
            }
            Input::Activity { run_id, event } => {
                tracing::trace!(run = %run_id, event, "hook");
                if let Some(task_id) = self.task_of_run(&run_id) {
                    let mono = self.meter.mono_ms();
                    if let Some(live) = self.live.get_mut(&task_id) {
                        live.last_activity = Instant::now();
                        live.last_activity_mono = mono;
                    }
                }
            }
            Input::Relay(event) => self.on_relay(event).await?,
            Input::Secrets(event) => self.on_secrets(event).await,
            Input::Installed(result) => self.on_installed(*result).await?,
            Input::WorkspaceDone {
                nonce,
                command,
                outcome,
            } => self.on_workspace_done(&nonce, &command, outcome).await?,
            Input::WorkspaceCleaned { ok } => self.on_workspace_cleaned(ok).await?,
            Input::Status(reply) => {
                let _ = reply.send(self.status_json());
            }
            Input::Shutdown(_) => {}
        }
        Ok(())
    }

    fn status_json(&self) -> Value {
        let tasks: Vec<Value> = self
            .tasks
            .values()
            .map(|t| {
                serde_json::json!({
                    "task_id": t.task_id, "state": t.state, "reason": t.reason, "attempts": t.attempts,
                    "working_ms": t.working_ms, "run_id": t.run_id,
                })
            })
            .collect();
        serde_json::json!({
            "instance_id": self.d.config.instance_id,
            "release": self.release_label(),
            "runtime": self.d.runtime,
            "state": self.meter.state,
            "boot_id": self.meter.boot_id(),
            "paused": self.paused.is_some(),
            "draining": self.draining,
            "link_connected": self.d.link.status.connected.load(Ordering::Relaxed),
            "lease_ok": self.lease_ok,
            "clock_blocked": self.clock_blocked,
            "budget_exhausted": self.d.relay.exhausted(),
            "managed": self.gate.managed,
            "gate_mode": self.gate.gate_mode,
            "runtime_flags": self.flags,
            "archive_recipient": self.archive_recipient.is_some(),
            "workspace_busy": self.workspace_busy,
            "tasks": tasks,
        })
    }

    // ── alerts and frames ───────────────────────────────────────────────────────────────────────

    async fn durable(&mut self, body: Body) -> anyhow::Result<()> {
        let mut tx = self.d.store.begin().await?;
        Store::outbox_push(&mut tx, &body).await?;
        tx.commit().await?;
        self.d.link.outbox_written();
        Ok(())
    }

    async fn alert(&mut self, code: &str, task_id: Option<&str>, detail: Value) {
        let severity = severity_of(code);
        self.alert_with(code, severity, task_id, detail).await;
    }

    async fn alert_with(
        &mut self,
        code: &str,
        severity: &str,
        task_id: Option<&str>,
        mut detail: Value,
    ) {
        crate::redact::redact_json(&mut detail);
        tracing::warn!(
            alert = code,
            severity,
            task = task_id.unwrap_or(""),
            "alert"
        );
        self.d.metrics.inc(
            "co_runtime_alerts_total",
            &vec![("code", code.to_owned()), ("severity", severity.to_owned())],
        );
        let body = Body::Alert(Alert {
            code: code.to_owned(),
            severity: severity.to_owned(),
            task_id: task_id.map(str::to_owned),
            detail,
        });
        if let Err(error) = self.durable(body).await {
            tracing::error!(error = %format!("{error:#}"), "supervisor: writing an alert");
        }
    }

    fn ack(&self, id: &str) {
        self.d.link.send(Body::Ack(Ack {
            ids: vec![id.to_owned()],
        }));
    }

    async fn mark_handled(&mut self, id: &str) -> anyhow::Result<()> {
        let mut tx = self.d.store.begin().await?;
        Store::mark_handled(&mut tx, id).await?;
        tx.commit().await?;
        self.last_down_id = Some(id.to_owned());
        self.update_hello();
        Ok(())
    }

    // ── transitions ─────────────────────────────────────────────────────────────────────────────

    fn meter_reason(&self, task_id: &str, to: &str, reason: &str, resumed: bool) -> MeterReason {
        match to {
            "working" if resumed => MeterReason::TaskResumed,
            "working" | "briefing" => MeterReason::TaskStarted,
            "waiting_client" => MeterReason::ClientReply,
            "waiting_operator" => match reason {
                "budget_exhausted" => MeterReason::BudgetStop,
                "operator_takeover" => MeterReason::OperatorTakeover,
                _ => MeterReason::OperatorReview,
            },
            "review" => {
                let pending = self
                    .live
                    .get(task_id)
                    .is_some_and(|_| reason == "approval_pending");
                if pending {
                    MeterReason::ApprovalPending
                } else if self.gate.managed {
                    MeterReason::OperatorReview
                } else {
                    MeterReason::ClientReview
                }
            }
            _ => MeterReason::TaskDone,
        }
    }

    /// One transition, one transaction (decision 9). `back_date` is the meter's `mono_ms` of the
    /// last activity for a stall; `handled` marks a down frame handled in the same transaction.
    /// `force` skips the table (operator commands).
    #[allow(clippy::too_many_lines, reason = "the transaction's parts in order")]
    async fn transition(
        &mut self,
        task_id: &str,
        to: &str,
        reason: &str,
        back_date: Option<u64>,
        handled: Option<&str>,
        force: bool,
    ) -> anyhow::Result<bool> {
        let Some(mut row) = self.tasks.get(task_id).cloned() else {
            return Ok(false);
        };
        let from = row.state.clone();
        if from == to || (!force && !allowed(&from, to)) || (force && terminal(&from)) {
            tracing::debug!(
                task = task_id,
                from,
                to,
                "supervisor: a transition not taken"
            );
            return Ok(false);
        }
        let now = Instant::now();
        let wall = OffsetDateTime::now_utc();
        // Memory changes only stick once the transaction commits (a failed commit would otherwise
        // leave meter gaps and phantom rows).
        let saved = (
            self.meter.clone(),
            self.diary.clone(),
            self.tasks.get(task_id).cloned(),
        );
        // Working time (leaving `working`).
        if let Some(live) = self.live.get_mut(task_id) {
            if to != "working" {
                live.failures = 0;
            }
            if from == "working"
                && let Some(since) = live.working_since.take()
            {
                row.working_ms += i64::try_from(since.elapsed().as_millis()).unwrap_or(0);
            }
            if to == "working" {
                live.working_since = Some(now);
                live.last_activity = now;
                live.last_progress = now;
                live.stuck_alerted = false;
            }
            if to == "briefing" {
                live.briefing_since = Some(now);
                // `managed`, `gate_mode` and `[gate]` changes apply at the next task boundary.
                live.gate = self.gate.clone();
            }
        }
        let resumed = row.resumed;
        if to == "working" {
            row.resumed = true;
        }
        row.state = to.to_owned();
        row.reason = reason.to_owned();
        self.tasks.insert(task_id.to_owned(), row.clone());
        // The activity state and its meter event.
        let prev = self.meter.state;
        let next = self.derived();
        let mut meter_event = None;
        if self.paused.is_none() && next != prev {
            let mreason = self.meter_reason(task_id, to, reason, resumed);
            meter_event =
                Some(
                    self.meter
                        .state_change(next, mreason, Some(task_id.to_owned()), back_date),
                );
        }
        // The diary.
        let (title, source) = self
            .live
            .get(task_id)
            .map(|l| (l.assign.title.clone(), l.assign.source.clone()))
            .unwrap_or_default_pair();
        self.diary.on_task(wall, task_id, &title, &source, to);
        if meter_event.is_some() {
            self.diary.on_state(wall, next);
        }
        let record = self.diary.snapshot(wall);
        let mono = meter_event
            .as_ref()
            .map_or_else(|| self.meter.mono_ms(), |e| e.mono_ms);
        let state_frame = Body::TaskState(TaskState {
            task_id: task_id.to_owned(),
            from: from.clone(),
            to: to.to_owned(),
            reason: reason.to_owned(),
            ts: wall,
            mono_ms: mono,
            run_id: row.run_id.clone(),
        });
        let committed: anyhow::Result<()> = async {
            let mut tx = self.d.store.begin().await?;
            Store::task_put(&mut tx, &row).await?;
            Store::outbox_push(&mut tx, &state_frame).await?;
            if let Some(event) = &meter_event {
                Store::spool_push(&mut tx, event).await?;
            }
            Store::diary_put(
                &mut tx,
                &crate::diary::hour_key(record.hour_start),
                &serde_json::to_string(&record)?,
                i64::from(record.revision),
            )
            .await?;
            Store::outbox_push(&mut tx, &Body::DiaryUpsert(Box::new(record))).await?;
            if let Some(id) = handled {
                Store::mark_handled(&mut tx, id).await?;
            }
            tx.commit().await?;
            Ok(())
        }
        .await;
        if let Err(error) = committed {
            let (meter, diary, old) = saved;
            self.meter = meter;
            self.diary = diary;
            match old {
                Some(old) => {
                    self.tasks.insert(task_id.to_owned(), old);
                }
                None => {
                    self.tasks.remove(task_id);
                }
            }
            return Err(error);
        }
        if let Some(id) = handled {
            self.last_down_id = Some(id.to_owned());
        }
        self.last_diary = now;
        self.d.link.outbox_written();
        if meter_event.is_some() {
            self.d.meter_wake.notify_one();
        }
        self.update_hello();
        tracing::info!(task = task_id, from, to, reason, "task.state");
        if terminal(to) {
            self.d.metrics.inc(
                "co_runtime_tasks_total",
                &vec![
                    ("adapter", runtime_name(self.d.runtime)),
                    ("outcome", to.to_owned()),
                ],
            );
            self.finish(task_id);
        }
        Ok(true)
    }

    /// Closes a run's tmux session (in the background).
    fn close_session(&self, run_id: &str) {
        if let Some(sessions) = self.d.sessions.clone() {
            let run_id = run_id.to_owned();
            tokio::spawn(async move { sessions.close_run(&run_id).await });
        }
    }

    /// A task reached a terminal state: stop its run, forget it.
    fn finish(&mut self, task_id: &str) {
        let run = self.live.get(task_id).and_then(|l| l.run_id.clone());
        if let Some(run_id) = run {
            self.close_session(&run_id);
            self.finalize_sessions(&run_id);
            self.watchers.remove(&run_id);
            let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
            self.stop_run(task_id, StopMode::AtTurnBoundary { grace }, None);
            self.d.relay.close_run(&run_id);
            self.d.runs.close(&run_id);
            self.run_index.remove(&run_id);
        }
        self.close_taken_over(|task| task == task_id);
        self.live.remove(task_id);
        self.tasks.remove(task_id);
    }

    // ── intake and runs ─────────────────────────────────────────────────────────────────────────

    /// Why intake is closed, if it is.
    fn intake_blocked(&self) -> Option<&'static str> {
        if self.shutting_down {
            Some("shutting_down")
        } else if self.paused.is_some() {
            Some("paused")
        } else if self.workspace_busy.as_deref() == Some("restore_workspace") {
            Some("restoring")
        } else if self.draining {
            Some("draining")
        } else if self.pending_upgrade.is_some() || self.upgrading {
            Some("upgrading")
        } else if !self.d.link.status.connected.load(Ordering::Relaxed) {
            Some("offline")
        } else if self.clock_blocked {
            Some("clock_unsynced")
        } else if !self.lease_ok {
            Some("secrets")
        } else if self.d.relay.exhausted() {
            Some("budget")
        } else if self.d.release.is_none() {
            Some("no_release")
        } else if self.adapter().is_none() {
            Some("no_adapter")
        } else if self.runtime_unhealthy {
            Some("runtime_unhealthy")
        } else if self.d.runtime == RuntimeKind::Openclaw && !self.flags.openclaw_allowed {
            Some("openclaw_not_allowed")
        } else {
            None
        }
    }

    /// Whether a run may start a working period now.
    fn can_work(&self) -> bool {
        self.paused.is_none()
            && !self.shutting_down
            && !self.clock_blocked
            && self.lease_ok
            && self.d.link.status.connected.load(Ordering::Relaxed)
            && self.adapter().is_some()
            && (self.d.runtime != RuntimeKind::Openclaw || self.flags.openclaw_allowed)
            && !self.d.relay.exhausted()
    }

    /// Fills free slots from the queue (IA §7.3).
    async fn schedule(&mut self) -> anyhow::Result<()> {
        if self.intake_blocked().is_some() {
            return Ok(());
        }
        let busy = self
            .tasks
            .values()
            .filter(|t| matches!(t.state.as_str(), "briefing" | "working"))
            .count();
        let max = usize::try_from(self.max_parallel()).unwrap_or(1).max(1);
        if busy >= max {
            return Ok(());
        }
        let mut queued: Vec<&TaskRow> = self
            .tasks
            .values()
            .filter(|t| t.state == "queued")
            .collect();
        queued.sort_by_key(|t| (t.priority, t.created_at));
        let picks: Vec<String> = queued
            .into_iter()
            .take(max - busy)
            .map(|t| t.task_id.clone())
            .collect();
        for task_id in picks {
            if self
                .transition(&task_id, "briefing", "slot_free", None, None, false)
                .await?
            {
                self.brief(&task_id);
            }
        }
        Ok(())
    }

    fn max_parallel(&self) -> u64 {
        // One Gateway serves one run (the alias run `openclaw`, IA §6.7).
        if self.d.runtime == RuntimeKind::Openclaw {
            return 1;
        }
        self.d
            .release
            .as_ref()
            .and_then(|r| r.loop_overrides.get("max_parallel_tasks").copied())
            .unwrap_or(u64::from(self.d.config.policy.max_parallel_tasks))
    }

    fn loop_value(&self, key: &str, default: u64) -> u64 {
        self.d
            .release
            .as_ref()
            .and_then(|r| r.loop_overrides.get(key).copied())
            .unwrap_or(default)
    }

    /// Briefing (decision 10): the worktree as uid `agent` through the launcher.
    fn brief(&mut self, task_id: &str) {
        let Some(live) = self.live.get(task_id) else {
            return;
        };
        let assign = live.assign.clone();
        let paths = self.d.config.paths.clone();
        let launcher = self.d.launcher.clone();
        let tx = self.tx.clone();
        let task_id = task_id.to_owned();
        let slug = self
            .d
            .release
            .as_ref()
            .and_then(|r| r.agent.get("slug").cloned())
            .unwrap_or_else(|| "agent".to_owned());
        tokio::spawn(async move {
            let result = crate::workdir::prepare(&*launcher, &paths, &assign, &slug)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Input::Briefed { task_id, result }).await;
        });
    }

    async fn on_briefed(
        &mut self,
        task_id: &str,
        result: Result<PathBuf, String>,
    ) -> anyhow::Result<()> {
        if self
            .tasks
            .get(task_id)
            .is_none_or(|t| t.state != "briefing")
        {
            return Ok(());
        }
        match result {
            Ok(dir) => {
                let can_work = self.can_work();
                if let Some(live) = self.live.get_mut(task_id) {
                    live.workdir = Some(dir);
                    if !can_work {
                        // Paused, revoked, offline or out of budget: the timers start it later.
                        live.retry_at = Some(Instant::now());
                    }
                }
                if can_work {
                    self.start_run(task_id, false).await?;
                }
            }
            Err(error) => {
                tracing::warn!(task = task_id, %error, "briefing failed");
                let failures = self.live.get_mut(task_id).map_or(3, |l| {
                    l.briefing_failures += 1;
                    l.briefing_failures
                });
                if failures >= 3 {
                    self.transition(task_id, "failed", "briefing_failed", None, None, false)
                        .await?;
                    self.alert(
                        "task.briefing_failed",
                        Some(task_id),
                        serde_json::json!({ "error": error }),
                    )
                    .await;
                } else {
                    self.brief(task_id);
                }
            }
        }
        Ok(())
    }

    /// The environment of a run (IA §11.5): built from scratch.
    fn run_env(&self, run_id: &str, task_id: &str) -> Vec<(String, String)> {
        let relay = self
            .d
            .config
            .relay
            .listen
            .first()
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:8787".to_owned());
        let home = self.d.config.paths.home.display().to_string();
        // The image's login PATH (PS §4.3): `agent`'s npm prefix, the image's global npm tools.
        let path =
            format!("{home}/.npm-global/bin:/opt/ever/npm-global/bin:/usr/local/bin:/usr/bin:/bin");
        vec![
            ("HOME".into(), home),
            ("PATH".into(), path),
            ("LANG".into(), "C.UTF-8".into()),
            ("TERM".into(), "xterm-256color".into()),
            ("EVER_RUN_ID".into(), run_id.to_owned()),
            ("EVER_TASK_ID".into(), task_id.to_owned()),
            (
                "EVER_MCP_SOCKET".into(),
                self.d
                    .config
                    .paths
                    .run_dir
                    .join("mcp.sock")
                    .display()
                    .to_string(),
            ),
            (
                "EVER_HOOK_SOCKET".into(),
                self.d
                    .config
                    .paths
                    .run_dir
                    .join("hook.sock")
                    .display()
                    .to_string(),
            ),
            (
                "ANTHROPIC_BASE_URL".into(),
                format!("http://{relay}/anthropic/r/{run_id}"),
            ),
            ("ANTHROPIC_API_KEY".into(), crate::relay::LOCAL_KEY.into()),
            (
                "OPENAI_BASE_URL".into(),
                format!("http://{relay}/openai/r/{run_id}/v1"),
            ),
            ("OPENAI_API_KEY".into(), crate::relay::LOCAL_KEY.into()),
        ]
    }

    /// The brief context (what `ever.get_task` returns): untrusted parts wrapped.
    fn brief_context(&self, task_id: &str) -> Value {
        let Some(live) = self.live.get(task_id) else {
            return Value::Null;
        };
        let a = &live.assign;
        let slug = self
            .d
            .release
            .as_ref()
            .and_then(|r| r.agent.get("slug").cloned())
            .unwrap_or_else(|| "agent".to_owned());
        let branch = a
            .branch_hint
            .clone()
            .unwrap_or_else(|| format!("{slug}/{}", a.task_id));
        let source = a.source.kind.clone();
        let thread: Vec<Value> = a
            .thread
            .iter()
            .map(|e| {
                serde_json::json!({
                    "actor": e.actor.display,
                    "kind": e.actor.kind,
                    "ts": e.ts.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
                    "text": crate::adapters::Untrusted::new(e.text.clone()).wrap(&source),
                })
            })
            .collect();
        let dod = a
            .definition_of_done
            .clone()
            .or_else(|| self.d.release.as_ref().map(Release::definition_of_done))
            .unwrap_or_default();
        serde_json::json!({
            "task": {
                "id": a.task_id,
                "title": a.title,
                "class": a.class,
                "priority": a.priority,
                "body": crate::adapters::Untrusted::new(a.body.clone()).wrap(&source),
                "source": { "kind": a.source.kind, "ref": a.source.reference, "url": a.source.url.clone().unwrap_or_default() },
                "repos": a.repos.iter().map(|r| serde_json::json!({"full_name": r.full_name, "default_branch": r.default_branch})).collect::<Vec<_>>(),
                "branch": branch,
            },
            "client": { "display_name": "the client" },
            "memory": { "paths": [] },
            "definition_of_done": dod,
            "deadline": a.deadline.map(|d| d.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()),
            "thread": thread,
        })
    }

    /// Starts (or resumes) a run of `task_id`.
    #[allow(clippy::too_many_lines, reason = "the TaskSpec's parts in order")]
    async fn start_run(&mut self, task_id: &str, resume: bool) -> anyhow::Result<()> {
        let Some(adapter) = self.adapter() else {
            return Ok(());
        };
        let Some(release) = self.d.release.clone() else {
            return Ok(());
        };
        let Some(mut row) = self.tasks.get(task_id).cloned() else {
            return Ok(());
        };
        let context = self.brief_context(task_id);
        let Some(live) = self.live.get_mut(task_id) else {
            return Ok(());
        };
        if live.run_id.is_some() {
            return Ok(());
        }
        let run_id = ulid::Ulid::new().to_string();
        let class = live.assign.class.clone();
        let caps = adapter.capabilities();
        let (model, fallbacks) = release.model_for(&class, caps.providers);
        let messages: Vec<String> = std::mem::take(&mut live.pending_messages);
        let resume_ref = if resume {
            row.session_ref.clone()
        } else {
            None
        };
        let runtime = runtime_name(self.d.runtime);
        let first_message = if resume_ref.is_some() && !messages.is_empty() {
            messages.join("\n\n")
        } else {
            let mut brief = release
                .brief(&runtime, &context)
                .unwrap_or_else(|e| format!("{e:#}"));
            for m in &messages {
                brief.push_str("\n\n");
                brief.push_str(m);
            }
            brief
        };
        let workdir = live
            .workdir
            .clone()
            .unwrap_or_else(|| self.d.config.paths.tasks.join(task_id));
        live.run_id = Some(run_id.clone());
        live.run_started = Some(Instant::now());
        live.last_activity = Instant::now();
        live.in_flight = 0;
        live.stopping = false;
        live.next = None;
        live.retry_at = None;
        live.turn = 0;
        live.began = false;
        let env = self.run_env(&run_id, task_id);
        let limits = RunLimits {
            max_turns: 250,
            wall_timeout: Duration::from_secs(
                self.loop_value("max_task_minutes", self.d.config.policy.max_task_minutes) * 60,
            ),
            idle_timeout: Duration::from_secs(
                self.loop_value(
                    "idle_timeout_minutes",
                    self.d.config.policy.idle_timeout_minutes,
                ) * 60,
            ),
        };
        let spec = TaskSpec {
            task_id: task_id.to_owned(),
            run_id: run_id.clone(),
            class: class.clone(),
            model,
            fallbacks,
            brief: crate::adapters::RenderedBrief {
                system_additions: String::new(),
                first_message,
            },
            workdir,
            extra_dirs: vec![self.d.config.paths.memory.clone()],
            resume: resume_ref,
            limits,
            env,
        };
        self.run_index.insert(run_id.clone(), task_id.to_owned());
        self.d.runs.open(&run_id, task_id);
        if let Some(sessions) = self.d.sessions.clone() {
            let (run, dir) = (
                run_id.clone(),
                spec_workdir_for_sessions(&spec_dir_hint(self, task_id)),
            );
            tokio::spawn(async move {
                if let Err(error) = sessions.open_run(&run, &dir).await {
                    tracing::debug!(error = %format!("{error:#}"), "sessions: the run's tmux session");
                }
            });
        }
        self.d.relay.open_run(
            &run_id,
            RunRoute {
                task_id: task_id.to_owned(),
                class: class.clone(),
                runtime: self.d.runtime,
                allowed: release.allowed_models(&class),
                cheap: release.models.get("cheap").cloned().unwrap_or_default(),
            },
        );
        row.run_id = Some(run_id.clone());
        row.attempts += 1;
        self.tasks.insert(task_id.to_owned(), row.clone());
        let mut tx = self.d.store.begin().await?;
        Store::task_put(&mut tx, &row).await?;
        Store::set_kv(&mut tx, &pending_key(task_id), "[]").await?;
        tx.commit().await?;
        let tx = self.tx.clone();
        let task = task_id.to_owned();
        tokio::spawn(async move {
            match adapter.start_task(spec).await {
                Ok(handle) => {
                    let stream = adapter.stream_events(&run_id);
                    let _ = tx
                        .send(Input::Started {
                            task_id: task.clone(),
                            run_id: run_id.clone(),
                            result: Ok(handle),
                        })
                        .await;
                    if let Ok(mut events) = stream {
                        while let Some(event) = events.next().await {
                            if tx
                                .send(Input::Adapter {
                                    run_id: run_id.clone(),
                                    event,
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    let _ = tx.send(Input::StreamEnded { run_id }).await;
                }
                Err(error) => {
                    let message = match &error {
                        AdapterError::Incompatible(v) => format!("incompatible:{v}"),
                        e => e.to_string(),
                    };
                    let _ = tx
                        .send(Input::Started {
                            task_id: task,
                            run_id,
                            result: Err(message),
                        })
                        .await;
                }
            }
        });
        Ok(())
    }

    async fn on_started(
        &mut self,
        task_id: &str,
        run_id: &str,
        result: Result<RunHandle, String>,
    ) -> anyhow::Result<()> {
        match result {
            Ok(handle) => {
                let current = self.task_of_run(run_id).is_some()
                    && self.live.get(task_id).is_some_and(|l| !l.stopping);
                if !current {
                    // Stopped (pause, cancel) while it was starting: never leave it unsupervised.
                    if let Some(adapter) = self.adapter() {
                        let run = run_id.to_owned();
                        tokio::spawn(async move {
                            let _ = adapter.stop(&run, StopMode::Interrupt).await;
                        });
                    }
                    return Ok(());
                }
                self.d.runs.set_pid(run_id, handle.pid);
                if let Some(session) = handle.session
                    && let Some(row) = self.tasks.get_mut(task_id)
                    && row.session_ref.as_deref() != Some(session.as_str())
                {
                    row.session_ref = Some(session);
                    let row = row.clone();
                    let mut tx = self.d.store.begin().await?;
                    Store::task_put(&mut tx, &row).await?;
                    tx.commit().await?;
                }
            }
            Err(error) => {
                tracing::warn!(task = task_id, %error, "the harness did not start");
                if error.starts_with("incompatible:") || error.starts_with("refused:") {
                    // IA §6.7 / §10.5: the runtime refuses work until it is healthy again; the task
                    // goes back to the queue rather than burning its retries.
                    self.alert(
                        "runtime.unhealthy",
                        Some(task_id),
                        serde_json::json!({ "error": error }),
                    )
                    .await;
                    self.runtime_unhealthy = true;
                    self.health_outdated = self.health_pending;
                    self.d.relay.close_run(run_id);
                    self.d.runs.close(run_id);
                    self.run_index.remove(run_id);
                    self.close_session(run_id);
                    if let Some(live) = self.live.get_mut(task_id) {
                        live.run_id = None;
                    }
                    let state = self
                        .tasks
                        .get(task_id)
                        .map(|t| t.state.clone())
                        .unwrap_or_default();
                    if state == "briefing" {
                        self.transition(task_id, "queued", "runtime_unhealthy", None, None, false)
                            .await?;
                    } else {
                        self.park_for_operator(task_id, "runtime_unhealthy", None)
                            .await?;
                    }
                    return Ok(());
                }
                if let Some(live) = self.live.get_mut(task_id) {
                    live.last_error =
                        Some((fingerprint("spawn", None, &error), true, "spawn".into()));
                }
                self.on_exit(run_id, None).await?;
            }
        }
        Ok(())
    }

    /// The task of a running run, or of a run an operator took over (its interactive harness
    /// asks for verdicts and tools in the run's name).
    fn task_of_run_or_taken(&self, run_id: &str) -> Option<String> {
        self.task_of_run(run_id)
            .or_else(|| self.taken_over.get(run_id).cloned())
    }

    fn task_of_run(&self, run_id: &str) -> Option<String> {
        if run_id == crate::relay::OPENCLAW_ALIAS && self.d.runtime == RuntimeKind::Openclaw {
            let mut live = self.live.iter().filter(|(_, l)| l.run_id.is_some());
            return match (live.next(), live.next()) {
                (Some((task, _)), None) => Some(task.clone()),
                _ => None,
            };
        }
        let task = self.run_index.get(run_id)?;
        let live = self.live.get(task)?;
        (live.run_id.as_deref() == Some(run_id)).then(|| task.clone())
    }

    async fn on_adapter(&mut self, run_id: &str, event: AdapterEvent) -> anyhow::Result<()> {
        let Some(task_id) = self.task_of_run(run_id) else {
            return Ok(());
        };
        let mono = self.meter.mono_ms();
        let state = self
            .tasks
            .get(&task_id)
            .map(|t| t.state.clone())
            .unwrap_or_default();
        let paused = self.paused.is_some();
        let Some(live) = self.live.get_mut(&task_id) else {
            return Ok(());
        };
        if event.is_activity() {
            live.last_activity = Instant::now();
            live.last_activity_mono = mono;
        }
        self.notify_watchers(run_id, &event);
        let Some(live) = self.live.get_mut(&task_id) else {
            return Ok(());
        };
        match event {
            AdapterEvent::Started { session } => {
                if let Some(session) = session
                    && let Some(row) = self.tasks.get_mut(&task_id)
                {
                    row.session_ref = Some(session);
                }
            }
            AdapterEvent::TurnStarted { turn } => {
                live.turn = turn;
                live.unconfirmed.retain(|(at, _)| *at >= turn);
                if state == "working" && live.working_since.is_none() && !paused && !live.stopping {
                    live.working_since = Some(Instant::now());
                }
                self.begin_working(&task_id, run_id).await?;
            }
            AdapterEvent::TurnEnded { .. } | AdapterEvent::Idle => {
                if live.after_turn.is_some() {
                    self.apply_after_turn(&task_id).await?;
                }
            }
            AdapterEvent::ToolCall { .. } => live.in_flight += 1,
            AdapterEvent::ToolResult { .. } => live.in_flight = live.in_flight.saturating_sub(1),
            AdapterEvent::FileChanged { path, .. } => {
                live.files_changed += 1;
                live.last_progress = Instant::now();
                live.stuck_alerted = false;
                self.diary.on_file(&path);
            }
            AdapterEvent::Commit { repo, sha, subject } => {
                live.commits += 1;
                live.last_progress = Instant::now();
                live.stuck_alerted = false;
                let branch = live.assign.branch_hint.clone().unwrap_or_default();
                self.diary.on_commit(&repo, &branch, &sha, &subject);
            }
            AdapterEvent::Error {
                kind,
                retryable,
                fingerprint,
                message,
            } => {
                tracing::info!(task = %task_id, kind, retryable, message = %crate::redact::redact(&message), "adapter error");
                live.last_error = Some((fingerprint, retryable, kind));
            }
            AdapterEvent::Exited { code, .. } => {
                self.on_exit(run_id, code).await?;
            }
            AdapterEvent::AssistantText { .. } | AdapterEvent::Usage(_) => {}
        }
        Ok(())
    }

    /// A run's first turn (or its first tool call, which may overtake the turn event: they travel
    /// different paths) starts its working period, once per run.
    pub(super) async fn begin_working(
        &mut self,
        task_id: &str,
        run_id: &str,
    ) -> anyhow::Result<()> {
        let state = self
            .tasks
            .get(task_id)
            .map(|t| t.state.clone())
            .unwrap_or_default();
        let Some(live) = self.live.get_mut(task_id) else {
            return Ok(());
        };
        if live.began
            || live.stopping
            || live.run_id.as_deref() != Some(run_id)
            || terminal(&state)
            || self.paused.is_some()
        {
            return Ok(());
        }
        live.began = true;
        if state == "working" {
            live.working_since.get_or_insert_with(Instant::now);
        } else {
            let reason = if state == "briefing" {
                "brief_ready"
            } else {
                "resumed"
            };
            self.transition(task_id, "working", reason, None, None, false)
                .await?;
        }
        Ok(())
    }

    async fn apply_after_turn(&mut self, task_id: &str) -> anyhow::Result<()> {
        let Some((to, reason)) = self.live.get_mut(task_id).and_then(|l| {
            l.after_turn_deadline = None;
            l.after_turn.take()
        }) else {
            return Ok(());
        };
        self.transition(task_id, &to, &reason, None, None, false)
            .await?;
        let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
        self.stop_run(task_id, StopMode::AtTurnBoundary { grace }, None);
        Ok(())
    }

    /// Stops a task's run (the exit arrives as an event); `next` follows it.
    fn stop_run(&mut self, task_id: &str, mode: StopMode, next: Option<Next>) {
        let Some(adapter) = self.adapter() else {
            return;
        };
        let Some(live) = self.live.get_mut(task_id) else {
            return;
        };
        let Some(run_id) = live.run_id.clone() else {
            live.next = next;
            return;
        };
        live.stopping = true;
        live.next = next;
        if let Some(since) = live.working_since.take() {
            // Working time stops counting when the run stops; the row keeps the state.
            if let Some(row) = self.tasks.get_mut(task_id) {
                row.working_ms += i64::try_from(since.elapsed().as_millis()).unwrap_or(0);
            }
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(error) = adapter.stop(&run_id, mode).await {
                tracing::debug!(%error, "stop");
                let _ = tx.send(Input::StreamEnded { run_id }).await;
            }
        });
    }

    /// A run ended (`Exited`, or its stream closed).
    async fn on_exit(&mut self, run_id: &str, code: Option<i32>) -> anyhow::Result<()> {
        let Some(task_id) = self.task_of_run(run_id) else {
            return Ok(());
        };
        // Its watchers' streams end (window 0, a take-over's window 2 waiting for this exit).
        self.watchers.remove(run_id);
        self.mcp_served.retain(|(run, _)| run != run_id);
        if self.taken_over.contains_key(run_id) {
            // The operator's interactive harness takes the run's place until the release: the
            // relay route and the index stay, and the sockets accept any harness process for it
            // (the window is not a child of the run's process).
            self.d.runs.open(run_id, &task_id);
        } else {
            self.d.relay.close_run(run_id);
            self.d.runs.close(run_id);
            self.run_index.remove(run_id);
            self.close_session(run_id);
            self.finalize_sessions(run_id);
        }
        let state = self
            .tasks
            .get(&task_id)
            .map(|t| t.state.clone())
            .unwrap_or_default();
        let Some(live) = self.live.get_mut(&task_id) else {
            return Ok(());
        };
        live.run_id = None;
        live.in_flight = 0;
        let unconfirmed = std::mem::take(&mut live.unconfirmed);
        let stopping = std::mem::take(&mut live.stopping);
        let next = live.next.take();
        let after_turn = live.after_turn.is_some();
        for (_, message) in unconfirmed {
            self.queue_message(&task_id, message, None).await?;
        }
        if after_turn {
            self.apply_after_turn(&task_id).await?;
            return Ok(());
        }
        if stopping {
            match next {
                Some(Next::Resume(messages)) => {
                    for m in messages {
                        self.queue_message(&task_id, m, None).await?;
                    }
                    if let Some(l) = self.live.get_mut(&task_id) {
                        l.retry_at = Some(Instant::now());
                    }
                }
                Some(Next::Fresh) => {
                    if let Some(row) = self.tasks.get_mut(&task_id) {
                        row.session_ref = None;
                        row.attempts = 0;
                    }
                    if let Some(l) = self.live.get_mut(&task_id) {
                        l.retry_at = Some(Instant::now());
                    }
                }
                None => self.retry_if_messages(&task_id, &state),
            }
            self.check_drained().await;
            return Ok(());
        }
        if matches!(state.as_str(), "working" | "briefing") {
            self.on_failure(&task_id, code).await?;
        } else {
            self.retry_if_messages(&task_id, &state);
        }
        Ok(())
    }

    /// A run ended while a reply waited for it: start the next one (a `waiting_client` task only;
    /// a task parked for the operator waits for `resume_task`).
    fn retry_if_messages(&mut self, task_id: &str, state: &str) {
        if let Some(l) = self.live.get_mut(task_id)
            && state == "waiting_client"
            && !l.pending_messages.is_empty()
        {
            l.retry_at = Some(Instant::now());
        }
    }

    /// Queues a rendered message for the task's next start, persisted with the down frame that
    /// carried it (`handled`), so an acked message is never lost.
    pub(super) async fn queue_message(
        &mut self,
        task_id: &str,
        text: String,
        handled: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(live) = self.live.get_mut(task_id) else {
            if let Some(id) = handled {
                self.mark_handled(id).await?;
            }
            return Ok(());
        };
        live.pending_messages.push(text);
        let json = serde_json::to_string(&live.pending_messages)?;
        let mut tx = self.d.store.begin().await?;
        Store::set_kv(&mut tx, &pending_key(task_id), &json).await?;
        if let Some(id) = handled {
            Store::mark_handled(&mut tx, id).await?;
        }
        tx.commit().await?;
        if let Some(id) = handled {
            self.last_down_id = Some(id.to_owned());
            self.update_hello();
        }
        Ok(())
    }

    /// Runs still briefing (no working period yet) stop and start again when work is allowed.
    pub(super) fn stop_briefing_runs(&mut self) {
        let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
        let briefing: Vec<String> = self
            .tasks
            .values()
            .filter(|t| t.state == "briefing")
            .filter(|t| {
                self.live
                    .get(&t.task_id)
                    .is_some_and(|l| l.run_id.is_some())
            })
            .map(|t| t.task_id.clone())
            .collect();
        for task_id in briefing {
            self.stop_run(
                &task_id,
                StopMode::AtTurnBoundary { grace },
                Some(Next::Fresh),
            );
        }
    }

    /// IA §7.3: retries with resume, loop detection, crash loops.
    async fn on_failure(&mut self, task_id: &str, code: Option<i32>) -> anyhow::Result<()> {
        let max_retries =
            self.loop_value("max_retries", u64::from(self.d.config.policy.max_retries));
        let window = self.dur(Duration::from_secs(600));
        let scale = self.d.time_scale.max(1);
        let Some(live) = self.live.get_mut(task_id) else {
            return Ok(());
        };
        let (fp, retryable, kind) = live.last_error.take().unwrap_or_else(|| {
            (
                fingerprint("exit", code, "exited without task_done"),
                true,
                "exit".into(),
            )
        });
        let now = Instant::now();
        live.crashes.retain(|t| now.duration_since(*t) < window);
        live.crashes.push(now);
        let crashes = live.crashes.len();
        live.failures += 1;
        let retries_used = u64::from(live.failures - 1);
        let Some(mut row) = self.tasks.get(task_id).cloned() else {
            return Ok(());
        };
        let fp_text = format!("{fp:016x}");
        if row.fingerprint == fp_text {
            row.fingerprint_count += 1;
        } else {
            row.fingerprint = fp_text;
            row.fingerprint_count = 1;
        }
        self.tasks.insert(task_id.to_owned(), row.clone());
        let mut tx = self.d.store.begin().await?;
        Store::task_put(&mut tx, &row).await?;
        tx.commit().await?;
        let severity = if crashes >= 3 { "warning" } else { "info" };
        self.alert_with(
            "runtime.crash",
            severity,
            Some(task_id),
            serde_json::json!({ "kind": kind, "code": code, "attempt": row.attempts }),
        )
        .await;
        if row.fingerprint_count >= 3 {
            self.park_for_operator(task_id, "loop_detected", None)
                .await?;
            self.alert(
                "task.loop_detected",
                Some(task_id),
                serde_json::json!({ "fingerprint": row.fingerprint }),
            )
            .await;
        } else if crashes >= 3 {
            self.park_for_operator(task_id, "runtime_crash", None)
                .await?;
        } else if !retryable && row.session_ref.is_none() {
            self.transition(task_id, "failed", "unrecoverable", None, None, false)
                .await?;
        } else if retries_used >= max_retries {
            self.park_for_operator(task_id, "retries_exhausted", None)
                .await?;
        } else {
            let backoff = if retries_used == 0 { 30 } else { 120 };
            if let Some(l) = self.live.get_mut(task_id) {
                l.retry_at = Some(now + self_backoff(backoff, scale));
            }
        }
        Ok(())
    }

    /// `working` (or `briefing`) → `waiting_operator`, stopping the run; a `briefing` task fails over
    /// to `queued` first is not needed: it moves straight to `waiting_operator` only from `working`.
    async fn park_for_operator(
        &mut self,
        task_id: &str,
        reason: &str,
        back_date: Option<u64>,
    ) -> anyhow::Result<()> {
        let state = self
            .tasks
            .get(task_id)
            .map(|t| t.state.clone())
            .unwrap_or_default();
        let moved = if state == "briefing" {
            self.transition(task_id, "failed", reason, back_date, None, false)
                .await?
        } else {
            self.transition(task_id, "waiting_operator", reason, back_date, None, false)
                .await?
        };
        if moved {
            let grace = self.dur(Duration::from_secs(self.d.config.policy.stop_grace_secs));
            self.stop_run(task_id, StopMode::AtTurnBoundary { grace }, None);
            if let Some(l) = self.live.get_mut(task_id) {
                l.retry_at = None;
            }
        }
        Ok(())
    }

    async fn on_relay(&mut self, event: RelayEvent) -> anyhow::Result<()> {
        match event {
            RelayEvent::Usage(sample) => {
                self.diary.on_usage(&sample);
                self.usage_buf.push(sample);
                if self.usage_buf.len() >= 50 {
                    self.flush_usage().await?;
                }
            }
            RelayEvent::Budget80 { used_micros } => {
                self.alert(
                    "budget.80",
                    None,
                    serde_json::json!({ "used_usd_micros": used_micros }),
                )
                .await;
            }
            RelayEvent::Budget100 { source } => {
                self.alert("budget.100", None, serde_json::json!({ "source": source }))
                    .await;
                let on_exhausted = self
                    .d
                    .release
                    .as_ref()
                    .and_then(|r| r.on_exhausted.clone())
                    .unwrap_or_else(|| self.d.config.policy.on_exhausted.clone());
                if on_exhausted == "downgrade_class" {
                    self.d.relay.set_downgrade(true);
                } else {
                    let working: Vec<String> = self
                        .tasks
                        .values()
                        .filter(|t| t.state == "working")
                        .map(|t| t.task_id.clone())
                        .collect();
                    for task_id in working {
                        self.park_for_operator(&task_id, "budget_exhausted", None)
                            .await?;
                    }
                    self.stop_briefing_runs();
                }
            }
            RelayEvent::ModelRefused { run_id, model } => {
                tracing::warn!(run = %run_id, model, "relay: model_not_allowed");
            }
        }
        Ok(())
    }

    async fn flush_usage(&mut self) -> anyhow::Result<()> {
        if self.usage_buf.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.usage_buf);
        self.last_usage_flush = Instant::now();
        self.durable(Body::UsageBatch(batch)).await
    }

    async fn on_secrets(&mut self, event: SecretsEvent) {
        match event {
            SecretsEvent::Ok => {
                if !self.lease_ok {
                    tracing::info!("secrets: bao-edge items read");
                }
                self.lease_ok = true;
                let _ = self.schedule().await;
            }
            SecretsEvent::Failed { detail } => {
                self.lease_ok = false;
                self.alert(
                    "secrets.lease_failed",
                    None,
                    serde_json::json!({ "detail": detail }),
                )
                .await;
            }
            SecretsEvent::RelayItem(item) => {
                // The `relay` item narrows; `config.update`'s list is kept beside it.
                let models = item["allowed_models"].as_array().map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                });
                self.d.relay.set_bao_models(models);
            }
            SecretsEvent::ArchiveRecipient(recipient) => self.archive_recipient = recipient,
        }
    }

    /// One lease per (run, server): the server starts once per run, before the agent acts; a
    /// later ask (an agent's own shell reaching `mcp.sock`) is refused. The network call runs off the
    /// supervisor's loop.
    fn on_mcp_env(
        &mut self,
        run_id: &str,
        server: &str,
        reply: oneshot::Sender<Result<McpExec, String>>,
    ) {
        // A taken-over run's interactive harness starts the release's servers too.
        let Some(task_id) = self.task_of_run_or_taken(run_id) else {
            let _ = reply.send(Err("run_unknown".into()));
            return;
        };
        // The alias run `openclaw` names whichever run the Gateway serves: the lease is that run's.
        let run_key = self
            .live
            .get(&task_id)
            .and_then(|l| l.run_id.clone())
            .unwrap_or_else(|| run_id.to_owned());
        let Some(declared) = self
            .d
            .release
            .as_ref()
            .and_then(|r| r.mcp_servers.iter().find(|s| s.name == server))
            .cloned()
        else {
            let _ = reply.send(Err(format!("mcp/{server} is not declared by the release")));
            return;
        };
        if !self.mcp_served.insert((run_key, server.to_owned())) {
            let _ = reply.send(Err(format!(
                "mcp/{server} was already started for this run"
            )));
            return;
        }
        let command = declared.command();
        let leases = self.d.leases.clone().filter(|l| l.declared(server));
        let metrics = self.d.metrics.clone();
        let server = server.to_owned();
        tokio::spawn(async move {
            let Some(leases) = leases else {
                let _ = reply.send(Ok(McpExec {
                    env: BTreeMap::new(),
                    command,
                }));
                return;
            };
            let result = leases.get(&server).await;
            let outcome = if result.is_ok() { "ok" } else { "error" };
            metrics.inc(
                "co_runtime_secret_leases_total",
                &vec![
                    ("source", "runtime_api".to_owned()),
                    ("outcome", outcome.to_owned()),
                ],
            );
            let _ = reply.send(
                result
                    .map(|env| McpExec { env, command })
                    .map_err(|e| format!("{e:#}")),
            );
        });
    }

    async fn on_installed(&mut self, result: Result<Release, String>) -> anyhow::Result<()> {
        self.upgrading = false;
        match result {
            Ok(release) => {
                self.install_adapters(&release).await;
                self.meter.release.clone_from(&release.label);
                self.diary.set_release(&release.label);
                self.d.release = Some(release);
                self.send_ready(BTreeMap::new()).await?;
                self.update_hello();
                self.schedule().await?;
            }
            Err(error) => {
                self.alert(
                    "release.install_failed",
                    None,
                    serde_json::json!({ "error": error }),
                )
                .await;
            }
        }
        Ok(())
    }

    /// Runs `install()` of the instance's adapter for `release`.
    pub async fn install_adapters(&mut self, release: &Release) {
        let Some(adapter) = self.adapter() else {
            return;
        };
        let runtime = runtime_name(self.d.runtime);
        let ctx = crate::adapters::ReleaseCtx {
            label: release.label.clone(),
            dir: release.dir.clone(),
            rendered: self.d.config.paths.rendered.join(&runtime),
            system_prompt: release.system_prompt(&runtime).unwrap_or_default(),
            mcp_servers: release
                .mcp_servers
                .iter()
                .filter(|s| s.runtimes.is_empty() || s.runtimes.contains(&runtime))
                .map(|s| (s.name.clone(), s.command()))
                .collect(),
            models: release.models.clone(),
        };
        if let Some(leases) = &self.d.leases {
            leases.declare(
                release
                    .mcp_servers
                    .iter()
                    .filter(|s| !s.secrets.is_empty())
                    .map(|s| s.name.clone()),
            );
        }
        if let Err(error) = adapter.install(&ctx).await {
            self.alert(
                "runtime.unhealthy",
                None,
                serde_json::json!({ "install": error.to_string() }),
            )
            .await;
        }
    }

    /// `instance.ready` (decision 31): once per installed release.
    ///
    /// # Errors
    /// SQLite.
    pub async fn send_ready(&mut self, durations: BTreeMap<String, u64>) -> anyhow::Result<()> {
        let Some(release) = self.d.release.as_ref().map(|r| r.label.clone()) else {
            return Ok(());
        };
        if !self.d.link.status.proto_1_1.load(Ordering::Relaxed) {
            // Sent once a 1.1.0 controller answers (spec 016 §3); a 1.0 one cannot parse it.
            self.ready_pending = Some(durations);
            return Ok(());
        }
        if self.d.store.kv("ready_sent_for").await?.as_deref() == Some(release.as_str()) {
            return Ok(());
        }
        let body = Body::InstanceReady(ever_one_instance_proto::link::InstanceReady {
            release: release.clone(),
            smoke: "skipped".to_owned(),
            durations,
            agent_version: crate::VERSION.to_owned(),
        });
        let mut tx = self.d.store.begin().await?;
        Store::outbox_push(&mut tx, &body).await?;
        Store::set_kv(&mut tx, "ready_sent_for", &release).await?;
        tx.commit().await?;
        self.d.link.outbox_written();
        Ok(())
    }

    /// Whether every run stopped (pause drain), then acks the pause.
    async fn check_drained(&mut self) {
        let Some(paused) = &self.paused else {
            return;
        };
        if paused.ack_ids.is_empty() || self.live.values().any(|l| l.run_id.is_some()) {
            return;
        }
        let ids = paused.ack_ids.clone();
        if let Some(p) = self.paused.as_mut() {
            p.ack_ids.clear();
        }
        for id in ids {
            let _ = self.mark_handled(&id).await;
            self.ack(&id);
        }
    }

    async fn shutdown(&mut self) {
        self.shutting_down = true;
        let grace = self.dur(Duration::from_secs(
            self.d.config.policy.stop_grace_secs.min(10),
        ));
        let tasks: Vec<String> = self
            .live
            .iter()
            .filter(|(_, l)| l.run_id.is_some())
            .map(|(t, _)| t.clone())
            .collect();
        for task_id in tasks {
            self.stop_run(&task_id, StopMode::AtTurnBoundary { grace }, None);
        }
        // The last event of a clean stop: out of `working` (IA §9.2 rule 4).
        if self.meter.state == InstanceState::Working {
            let event = self.meter.state_change(
                InstanceState::Waiting,
                MeterReason::Upgrade,
                self.working_task(),
                None,
            );
            if let Ok(mut tx) = self.d.store.begin().await
                && Store::spool_push(&mut tx, &event).await.is_ok()
            {
                let _ = tx.commit().await;
            }
            self.d.meter_wake.notify_one();
        }
        let _ = self.flush_usage().await;
    }
}

trait DefaultPair {
    fn unwrap_or_default_pair(self) -> (String, ever_one_instance_proto::link::TaskSource);
}

impl DefaultPair for Option<(String, ever_one_instance_proto::link::TaskSource)> {
    fn unwrap_or_default_pair(self) -> (String, ever_one_instance_proto::link::TaskSource) {
        self.unwrap_or_else(|| {
            (
                String::new(),
                ever_one_instance_proto::link::TaskSource {
                    kind: "unknown".into(),
                    reference: String::new(),
                    url: None,
                    thread_id: None,
                },
            )
        })
    }
}

fn self_backoff(secs: u64, scale: u32) -> Duration {
    Duration::from_secs(secs) / scale.max(1)
}

fn pending_key(task_id: &str) -> String {
    format!("pending:{task_id}")
}

fn spec_dir_hint(s: &Supervisor, task_id: &str) -> PathBuf {
    s.live
        .get(task_id)
        .and_then(|l| l.workdir.clone())
        .unwrap_or_else(|| s.d.config.paths.tasks.clone())
}

fn spec_workdir_for_sessions(dir: &std::path::Path) -> PathBuf {
    dir.to_path_buf()
}

/// `claude-code`, `codex`, … (the wire names).
#[must_use]
pub fn runtime_name(kind: RuntimeKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::allowed;

    #[test]
    fn the_task_table_is_ia_7_2() {
        for (from, to) in [
            ("new", "queued"),
            ("queued", "briefing"),
            ("briefing", "working"),
            ("briefing", "failed"),
            ("working", "waiting_client"),
            ("working", "waiting_operator"),
            ("working", "review"),
            ("working", "done"),
            ("waiting_client", "working"),
            ("waiting_operator", "working"),
            ("review", "done"),
            ("review", "working"),
            ("queued", "cancelled"),
            ("review", "failed"),
        ] {
            assert!(allowed(from, to), "{from} → {to}");
        }
        for (from, to) in [
            ("queued", "working"),
            ("done", "working"),
            ("cancelled", "failed"),
            ("waiting_client", "done"),
            ("new", "cancelled"),
        ] {
            assert!(!allowed(from, to), "{from} → {to}");
        }
    }
}
