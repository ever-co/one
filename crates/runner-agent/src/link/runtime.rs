//! What the agent does with a command (spec 025 decisions 13, 13a, 14): find its handler, run
//! it off the link's reading path, remember its key, queue the result.
//!
//! - A command is refused without running when its name or key is malformed, when it has
//!   expired (judged by One's clock, learnt at `welcome`), or when the agent has no handler for
//!   it (`unsupported`).
//! - **One key, one effect**: a key that already succeeded is answered from the record and the
//!   handler does not run again; a key that is still running is answered `accepted`.
//! - At most [`MAX_IN_FLIGHT`] commands run at once; one more is answered `busy`.
//! - **Tasks** (decision 13a): a handler that says it is a task is answered `accepted` at once and
//!   runs on; its state is journalled ([`super::tasks::Tasks`]), so the same key sent again — after
//!   a reconnect or a restart — answers the task's state and never runs it twice. `task.status {
//!   key }` and `task.clean { key }` are built in.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_node_proto::Frame;
use ever_one_node_proto::command::{self, Command, CommandResult, ErrorCode, Outcome};
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::task::{TaskState, TaskStatus};
use futures_util::FutureExt as _;
use tokio::sync::Semaphore;

use super::outbox::Outbox;
use super::tasks::{CleanError, Tasks};

/// Commands running at once at most.
pub const MAX_IN_FLIGHT: usize = 16;

tokio::task_local! {
    /// The moment the running command expires, on this host's monotonic clock.
    static DEADLINE: Option<std::time::Instant>;
    /// What the running command was verified under: the id of One's pinned key and this node.
    static SIGNED: Option<String>;
}

/// The moment the command a handler is running expires (when it has an expiry), on this host's
/// monotonic clock: the runtime drops the handler then. A handler doing several steps checks the
/// time left before each one and answers before this moment rather than being cut off. `None`
/// outside a command or for a command without an expiry.
#[must_use]
pub fn deadline() -> Option<std::time::Instant> {
    DEADLINE.try_with(|deadline| *deadline).ok().flatten()
}
/// What the command a handler is running was verified under (spec 025 decision 14): the
/// [`crate::identity::signer_id`] of One's command key this node pinned, when the runtime checked
/// the command's signature against it. `None` while nothing is pinned (an agent that has not
/// enrolled for a certificate, or a runtime without an identity), and outside a command. A
/// handler reads it and never checks a signature itself.
#[must_use]
pub fn signed_under() -> Option<String> {
    SIGNED.try_with(Clone::clone).ok().flatten()
}

/// Keys whose result is remembered.
pub const JOURNAL_CAPACITY: usize = 1024;

/// Handles one command name.
#[async_trait]
pub trait CommandHandler: Send + Sync {
    /// Does the command and says how it ended. Called at most once per idempotency key that
    /// succeeded; a failed key may be sent again, so a handler leaves nothing half-done that a
    /// second run would trip over.
    async fn handle(&self, command: &Command) -> Outcome;

    /// Whether the command runs as a task (decision 13a): answered `accepted` at once, run on,
    /// its state journalled under its key.
    fn is_task(&self) -> bool {
        false
    }

    /// Runs the command as a task. By default [`CommandHandler::handle`]; a task that reports
    /// progress or keeps leftovers between steps uses `task`.
    async fn run_task(&self, command: &Command, task: &TaskContext) -> Outcome {
        let _ = task;
        self.handle(command).await
    }
}

/// What a running task may use: its key, a directory for its leftovers, and progress.
pub struct TaskContext {
    key: String,
    tasks: Arc<Tasks>,
    outbox: Arc<Outbox>,
}

impl std::fmt::Debug for TaskContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskContext")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl TaskContext {
    /// The task's key.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// A directory for what the task keeps between steps; `task.clean` removes it. `None`
    /// without a state directory.
    #[must_use]
    pub fn scratch(&self) -> Option<std::path::PathBuf> {
        self.tasks.scratch(&self.key)
    }

    /// Records the task's progress and sends it to One as a `task.progress` event.
    pub fn progress(&self, progress: serde_json::Value) {
        if let Some(mut status) = self.tasks.get(&self.key) {
            status.progress = progress.clone();
            self.tasks.update(&status);
        }
        let _ = self.outbox.event(Event {
            kind: Event::TASK_PROGRESS.to_owned(),
            at_ms: local_ms(),
            task: Some(self.key.clone()),
            data: progress,
        });
    }
}

/// The handlers the agent has, by command name. Its keys are the command set the agent
/// advertises in `hello`.
#[derive(Clone, Default)]
pub struct Handlers {
    map: BTreeMap<String, Arc<dyn CommandHandler>>,
}

impl std::fmt::Debug for Handlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.map.keys()).finish()
    }
}

impl Handlers {
    /// No handlers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or replaces) the handler of `name`. A name that is not a command name is ignored:
    /// it could never be sent.
    #[must_use]
    pub fn with(mut self, name: &str, handler: Arc<dyn CommandHandler>) -> Self {
        if command::valid_name(name) {
            self.map.insert(name.to_owned(), handler);
        }
        self
    }

    /// These handlers with `other`'s added; `other` wins where both handle a name.
    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        self.map.extend(other.map);
        self
    }

    /// The command names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    fn get(&self, name: &str) -> Option<Arc<dyn CommandHandler>> {
        self.map.get(name).cloned()
    }
}

#[derive(Default)]
struct Journal {
    done: HashMap<String, Outcome>,
    order: VecDeque<String>,
    running: HashSet<String>,
}

impl Journal {
    fn record(&mut self, key: &str, outcome: &Outcome) {
        self.running.remove(key);
        if !matches!(outcome, Outcome::Ok { .. }) {
            // A failure is not remembered: the same key may be tried again.
            return;
        }
        if self.done.insert(key.to_owned(), outcome.clone()).is_none() {
            self.order.push_back(key.to_owned());
        }
        while self.order.len() > JOURNAL_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.done.remove(&oldest);
            }
        }
    }
}

fn local_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The agent's command runtime.
pub struct Runtime {
    handlers: Handlers,
    journal: Mutex<Journal>,
    permits: Arc<Semaphore>,
    outbox: Arc<Outbox>,
    /// One's clock minus this host's, in milliseconds.
    clock_offset_ms: AtomicI64,
    /// Whether a `welcome` set the offset.
    clock_synced: AtomicBool,
    /// The node's identity: once One's key is pinned, unsigned commands are refused.
    identity: std::sync::OnceLock<crate::identity::Identity>,
    /// The host-side audit file.
    audit: std::sync::OnceLock<Arc<crate::audit::Audit>>,
    /// The agent policy One pushed (spec 025), reported at `hello`.
    policy: std::sync::OnceLock<Arc<crate::policy::Policy>>,
    /// The local permission layer, checked before any handler runs.
    permissions: std::sync::OnceLock<Arc<crate::permissions::Permissions>>,
    /// The task journal (in memory unless [`Runtime::set_tasks`] gave one on disk).
    tasks: std::sync::OnceLock<Arc<Tasks>>,
    /// The kinds of ask One answers (its last `welcome`).
    answered: Mutex<Vec<String>>,
    /// The asks waiting for their reply, by id.
    asking: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Outcome>>>,
}

/// How long an ask waits for One's reply.
pub const ASK_WITHIN: Duration = Duration::from_secs(10);

/// Why an ask got no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AskError {
    /// One does not answer this kind (its `welcome` did not list it, or it is an older One).
    #[error("One does not answer `{0}`")]
    NotAnswered(String),
    /// One refused or failed.
    #[error("One refused: {code}: {message}")]
    Refused {
        /// Why, for code.
        code: String,
        /// Why, for a person.
        message: String,
    },
    /// No reply within [`ASK_WITHIN`] (the link is down, or One is slow).
    #[error("One did not reply in time")]
    Timeout,
}

/// What asks One for something only One holds, just in time: the link's runtime, or a test's
/// stand-in.
#[async_trait]
pub trait Asker: Send + Sync {
    /// One's answer to `payload` of `kind`, held in memory only by the caller.
    ///
    /// # Errors
    /// [`AskError`].
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, AskError>;
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("handlers", &self.handlers)
            .finish_non_exhaustive()
    }
}

impl Runtime {
    /// A runtime with these handlers, sending through `outbox`.
    #[must_use]
    pub fn new(handlers: Handlers, outbox: Arc<Outbox>) -> Arc<Self> {
        Arc::new(Self {
            handlers,
            journal: Mutex::new(Journal::default()),
            permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            outbox,
            clock_offset_ms: AtomicI64::new(0),
            clock_synced: AtomicBool::new(false),
            identity: std::sync::OnceLock::new(),
            audit: std::sync::OnceLock::new(),
            policy: std::sync::OnceLock::new(),
            permissions: std::sync::OnceLock::new(),
            tasks: std::sync::OnceLock::new(),
            answered: Mutex::new(Vec::new()),
            asking: Mutex::new(HashMap::new()),
        })
    }

    /// Journals tasks in `tasks` (before the first command).
    pub fn set_tasks(&self, tasks: Arc<Tasks>) {
        let _ = self.tasks.set(tasks);
    }

    fn tasks(&self) -> &Arc<Tasks> {
        self.tasks.get_or_init(|| Arc::new(Tasks::in_memory()))
    }

    /// Checks every command's signature against `identity`'s pinned key from now on.
    pub fn set_identity(&self, identity: crate::identity::Identity) {
        let _ = self.identity.set(identity);
    }

    /// Writes a line before and after every command, and for every refusal, to `audit`.
    pub fn set_audit(&self, audit: Arc<crate::audit::Audit>) {
        let _ = self.audit.set(audit);
    }

    /// Holds the agent policy from now on: its hash goes into every `hello`.
    pub fn set_policy(&self, policy: Arc<crate::policy::Policy>) {
        let _ = self.policy.set(policy);
    }

    /// Checks every command against `permissions` before its handler runs.
    pub fn set_permissions(&self, permissions: Arc<crate::permissions::Permissions>) {
        let _ = self.permissions.set(permissions);
    }

    /// The hash of the policy One last pushed, when it pushed one.
    #[must_use]
    pub fn policy_hash(&self) -> Option<String> {
        self.policy.get().and_then(|p| p.hash())
    }

    fn audit(&self, phase: crate::audit::Phase, command: &Command, outcome: Option<&str>) {
        if let Some(audit) = self.audit.get() {
            audit.record(phase, command, outcome);
        }
    }

    /// Sends a refusal and writes it down.
    async fn refuse(&self, command: &Command, outcome: Outcome) {
        if let Outcome::Error { code, .. } = &outcome {
            self.audit(crate::audit::Phase::Refused, command, Some(code.as_str()));
        }
        self.outbox
            .control(Frame::Result(CommandResult {
                id: command.id.clone(),
                key: command.key.clone(),
                outcome,
                principal: command.principal.clone(),
                replayed: false,
            }))
            .await;
    }

    /// The command names the agent advertises: its handlers' and the built-in `task.*`.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        let mut names = self.handlers.names();
        names.extend([
            command::TASK_CLEAN.to_owned(),
            command::TASK_STATUS.to_owned(),
        ]);
        names.sort();
        names.dedup();
        names
    }

    /// The outbox (log, metric and event producers push here).
    #[must_use]
    pub fn outbox(&self) -> &Arc<Outbox> {
        &self.outbox
    }

    /// One's clock minus this host's, once a `welcome` told it (`None` before).
    #[must_use]
    pub fn clock_offset(&self) -> Option<i64> {
        self.clock_synced
            .load(Ordering::Relaxed)
            .then(|| self.clock_offset_ms.load(Ordering::Relaxed))
    }

    /// Now, by One's clock.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        local_ms().saturating_add_signed(self.clock_offset_ms.load(Ordering::Relaxed))
    }

    /// Learns One's clock (from `welcome`): expiry is judged by it, so a host whose clock is
    /// off neither refuses fresh commands nor runs stale ones.
    pub(crate) fn sync_clock(&self, server_now_ms: u64) {
        if server_now_ms == 0 {
            return;
        }
        let offset = i128::from(server_now_ms) - i128::from(local_ms());
        self.clock_offset_ms
            .store(i64::try_from(offset).unwrap_or(0), Ordering::Relaxed);
        self.clock_synced.store(true, Ordering::Relaxed);
    }

    /// Learns One's clock and which asks it answers, from `welcome`.
    pub(crate) fn welcomed(&self, welcome: &ever_one_node_proto::Welcome) {
        self.sync_clock(welcome.now_ms);
        self.answers(&welcome.asks);
    }

    /// Learns which asks One answers.
    fn answers(&self, kinds: &[String]) {
        kinds.clone_into(&mut self.answered.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Hands One's reply to the ask waiting for it (a late one, after its timeout, is dropped).
    pub(crate) fn reply(&self, reply: ever_one_node_proto::Reply) {
        let waiter = self
            .asking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&reply.id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply.outcome);
        }
    }

    fn journal(&self) -> std::sync::MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a command off the link. Returns at once: the handler runs in its own task and the
    /// result goes to the outbox.
    pub(crate) async fn accept(self: &Arc<Self>, command: Command) {
        let reply = |outcome: Outcome, replayed: bool| {
            Frame::Result(CommandResult {
                id: command.id.clone(),
                key: command.key.clone(),
                outcome,
                principal: command.principal.clone(),
                replayed,
            })
        };
        if !command::valid_name(&command.name) || !command::valid_key(&command.key) {
            let refusal = Outcome::error(ErrorCode::INVALID, "malformed command name or key");
            return self.refuse(&command, refusal).await;
        }
        // Decision 14: only the One this node enrolled with may command it. What the command
        // was verified under goes to its handler ([`signed_under`]).
        let signed = match self
            .identity
            .get()
            .map(|identity| identity.signer(&command))
        {
            Some(crate::identity::Signer::Refused) => {
                let refusal = Outcome::error(
                    ErrorCode::FORBIDDEN,
                    "the command is not signed by the Ever One this node enrolled with",
                );
                return self.refuse(&command, refusal).await;
            }
            Some(crate::identity::Signer::Pinned(under)) => Some(under),
            Some(crate::identity::Signer::Unpinned) | None => None,
        };
        let now = self.now_ms();
        if command.expired_at(now) {
            let refusal =
                Outcome::error(ErrorCode::EXPIRED, "the command arrived after its expiry");
            return self.refuse(&command, refusal).await;
        }
        if matches!(
            command.name.as_str(),
            command::TASK_STATUS | command::TASK_CLEAN
        ) {
            return self.task_command(&command).await;
        }
        let Some(handler) = self.handlers.get(&command.name) else {
            let refusal = Outcome::error(
                ErrorCode::UNSUPPORTED,
                format!("this agent does not handle `{}`", command.name),
            );
            return self.refuse(&command, refusal).await;
        };
        // The local permission layer, before any handler runs. The refusal says why, to One and in
        // the audit file.
        if let Some(permissions) = self.permissions.get()
            && let Err(why) = permissions.allows(&command)
        {
            self.audit(
                crate::audit::Phase::Refused,
                &command,
                Some(&format!("{}: {why}", ErrorCode::FORBIDDEN)),
            );
            self.outbox
                .control(reply(Outcome::error(ErrorCode::FORBIDDEN, why), false))
                .await;
            return;
        }
        // A task by the catalogue (`apply`, `agent.update`, …) or by its handler's say.
        if handler.is_task() || command::is_task(&command.name) {
            return self.accept_task(command, handler, signed).await;
        }
        // Decide under one lock: replay, already running, or start.
        let early = {
            let mut journal = self.journal();
            if let Some(outcome) = journal.done.get(&command.key) {
                Some(reply(outcome.clone(), true))
            } else if journal.running.contains(&command.key) {
                Some(reply(
                    Outcome::Accepted {
                        task: TaskStatus {
                            key: command.key.clone(),
                            command: command.name.clone(),
                            state: TaskState::InProgress,
                            ..TaskStatus::default()
                        },
                    },
                    false,
                ))
            } else {
                match self.permits.clone().try_acquire_owned() {
                    Ok(permit) => {
                        journal.running.insert(command.key.clone());
                        drop(journal);
                        self.start(command, handler, permit, now, signed);
                        return;
                    }
                    Err(_) => Some(reply(
                        Outcome::error(ErrorCode::BUSY, "too many commands in flight"),
                        false,
                    )),
                }
            }
        };
        if let Some(frame) = early {
            self.outbox.control(frame).await;
        }
    }

    /// `task.status { key }` and `task.clean { key }`.
    async fn task_command(&self, command: &Command) {
        let reply = |outcome: Outcome| {
            Frame::Result(CommandResult {
                id: command.id.clone(),
                key: command.key.clone(),
                outcome,
                principal: command.principal.clone(),
                replayed: false,
            })
        };
        let Some(key) = command
            .payload
            .get("key")
            .and_then(serde_json::Value::as_str)
            .filter(|k| command::valid_key(k))
        else {
            let refusal = Outcome::error(ErrorCode::INVALID, "`key` names the task");
            return self.refuse(command, refusal).await;
        };
        let outcome = if command.name == command::TASK_STATUS {
            let status = self
                .tasks()
                .get(key)
                .unwrap_or_else(|| TaskStatus::not_started(key));
            Outcome::Ok {
                value: serde_json::to_value(status).unwrap_or_default(),
            }
        } else {
            self.audit(crate::audit::Phase::Before, command, None);
            let outcome = match self.tasks().clean(key) {
                Ok(cleaned) => Outcome::Ok {
                    value: serde_json::json!({ "key": key, "cleaned": cleaned }),
                },
                Err(CleanError::Running) => {
                    Outcome::error(ErrorCode::CONFLICT, "the task still runs")
                }
            };
            self.audit(
                crate::audit::Phase::After,
                command,
                Some(outcome_code(&outcome).as_str()),
            );
            outcome
        };
        self.outbox.control(reply(outcome)).await;
    }

    /// A command whose handler is a task: its journalled state, or a new task.
    async fn accept_task(
        self: &Arc<Self>,
        command: Command,
        handler: Arc<dyn CommandHandler>,
        signed: Option<String>,
    ) {
        let reply = |outcome: Outcome, replayed: bool| {
            Frame::Result(CommandResult {
                id: command.id.clone(),
                key: command.key.clone(),
                outcome,
                principal: command.principal.clone(),
                replayed,
            })
        };
        let tasks = self.tasks().clone();
        let frame = match tasks.get(&command.key) {
            Some(status) => reply(answer_of(status), true),
            None => match self.permits.clone().try_acquire_owned() {
                Err(_) => reply(
                    Outcome::error(ErrorCode::BUSY, "too many commands in flight"),
                    false,
                ),
                Ok(permit) => {
                    let status = TaskStatus {
                        key: command.key.clone(),
                        command: command.name.clone(),
                        state: TaskState::InProgress,
                        started_at_ms: Some(local_ms()),
                        ..TaskStatus::default()
                    };
                    if tasks.begin(&status) {
                        let frame = reply(Outcome::Accepted { task: status }, false);
                        self.run_task(command, handler, tasks, permit, signed);
                        self.outbox.control(frame).await;
                        return;
                    }
                    // The same key began meanwhile: answer its state.
                    let status = tasks
                        .get(&command.key)
                        .unwrap_or_else(|| TaskStatus::not_started(&command.key));
                    reply(answer_of(status), true)
                }
            },
        };
        self.outbox.control(frame).await;
    }

    /// Runs a task to its end, journalling how it ended and telling One (`task.ended`). A task
    /// has no deadline: a command's expiry is about when it may start.
    fn run_task(
        self: &Arc<Self>,
        command: Command,
        handler: Arc<dyn CommandHandler>,
        tasks: Arc<Tasks>,
        permit: tokio::sync::OwnedSemaphorePermit,
        signed: Option<String>,
    ) {
        let runtime = self.clone();
        self.audit(crate::audit::Phase::Before, &command, None);
        tokio::spawn(async move {
            let context = TaskContext {
                key: command.key.clone(),
                tasks: tasks.clone(),
                outbox: runtime.outbox.clone(),
            };
            let outcome = SIGNED
                .scope(
                    signed,
                    AssertUnwindSafe(handler.run_task(&command, &context)).catch_unwind(),
                )
                .await
                .unwrap_or_else(|_| {
                    Outcome::error(ErrorCode::FAILED, "the command's handler crashed")
                });
            let mut status = tasks.get(&command.key).unwrap_or_else(|| TaskStatus {
                key: command.key.clone(),
                command: command.name.clone(),
                ..TaskStatus::default()
            });
            status.ended_at_ms = Some(local_ms());
            match &outcome {
                Outcome::Ok { value } => {
                    status.state = TaskState::Succeeded;
                    status.result = value.clone();
                }
                Outcome::Accepted { .. } => {
                    status.state = TaskState::Failed;
                    status.error = Some("the task's handler answered `accepted`".into());
                }
                Outcome::Error {
                    message, failure, ..
                } => {
                    status.state = TaskState::Failed;
                    status.error = Some(message.clone());
                    // A failure always says how to try again.
                    status.failure = Some(failure.clone().unwrap_or_else(|| {
                        ever_one_node_proto::command::Failure::new(
                            "run",
                            "send `task.clean` for this key, then the same key again to run it anew",
                        )
                    }));
                }
            }
            tasks.update(&status);
            runtime.audit(
                crate::audit::Phase::After,
                &command,
                Some(outcome_code(&outcome).as_str()),
            );
            drop(permit);
            let _ = runtime.outbox.event(Event {
                kind: Event::TASK_ENDED.to_owned(),
                at_ms: local_ms(),
                task: Some(command.key.clone()),
                data: serde_json::to_value(&status).unwrap_or_default(),
            });
        });
    }

    fn start(
        self: &Arc<Self>,
        command: Command,
        handler: Arc<dyn CommandHandler>,
        permit: tokio::sync::OwnedSemaphorePermit,
        now: u64,
        signed: Option<String>,
    ) {
        let runtime = self.clone();
        self.audit(crate::audit::Phase::Before, &command, None);
        let left = command
            .expires_at_ms
            .map(|at| Duration::from_millis(at.saturating_sub(now)));
        // A deadline too far away to name is no deadline.
        let deadline = left.and_then(|left| std::time::Instant::now().checked_add(left));
        tokio::spawn(async move {
            let run = SIGNED.scope(
                signed,
                DEADLINE.scope(
                    deadline,
                    AssertUnwindSafe(handler.handle(&command)).catch_unwind(),
                ),
            );
            let finished = match left {
                Some(left) => tokio::time::timeout(left, run).await.ok(),
                None => Some(run.await),
            };
            let outcome = match finished {
                Some(Ok(outcome)) => outcome,
                Some(Err(_)) => Outcome::error(ErrorCode::FAILED, "the command's handler crashed"),
                None => Outcome::error(
                    ErrorCode::EXPIRED,
                    "the command did not finish before its expiry",
                ),
            };
            runtime.journal().record(&command.key, &outcome);
            let code = outcome_code(&outcome);
            runtime.audit(crate::audit::Phase::After, &command, Some(&code));
            drop(permit);
            runtime
                .outbox
                .control(Frame::Result(CommandResult {
                    id: command.id,
                    key: command.key,
                    outcome,
                    principal: command.principal,
                    replayed: false,
                }))
                .await;
        });
    }
}

/// How an outcome reads in the audit file.
fn outcome_code(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok { .. } => "ok".to_owned(),
        Outcome::Accepted { .. } => "accepted".to_owned(),
        Outcome::Error { code, .. } => code.as_str().to_owned(),
    }
}

/// The answer to a key whose task the journal has: its result once it succeeded, its failure
/// once it failed, `accepted` with its state while it runs.
fn answer_of(status: TaskStatus) -> Outcome {
    match status.state {
        TaskState::Succeeded => Outcome::Ok {
            value: status.result,
        },
        TaskState::Failed => Outcome::Error {
            code: ErrorCode::new(ErrorCode::FAILED),
            message: status.error.unwrap_or_else(|| "the task failed".to_owned()),
            failure: status.failure,
        },
        _ => Outcome::Accepted { task: status },
    }
}

#[async_trait]
impl Asker for Runtime {
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, AskError> {
        let answered = self
            .answered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|k| k == kind);
        if !answered {
            return Err(AskError::NotAnswered(kind.to_owned()));
        }
        let id = format!("ask_{}", ulid::Ulid::new().to_string().to_lowercase());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.asking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), tx);
        self.outbox
            .control(Frame::Ask(ever_one_node_proto::Ask {
                id: id.clone(),
                kind: kind.to_owned(),
                payload,
            }))
            .await;
        let got = tokio::time::timeout(ASK_WITHIN, rx).await;
        self.asking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        match got {
            Ok(Ok(Outcome::Ok { value })) => Ok(value),
            Ok(Ok(Outcome::Error { code, message, .. })) => Err(AskError::Refused {
                code: code.as_str().to_owned(),
                message,
            }),
            Ok(Ok(Outcome::Accepted { .. })) => Err(AskError::Refused {
                code: ErrorCode::INVALID.to_owned(),
                message: "an ask is answered at once, not as a task".into(),
            }),
            Ok(Err(_)) | Err(_) => Err(AskError::Timeout),
        }
    }
}

/// A handler from a function, for the commands that need no state.
pub struct HandlerFn<F>(pub F);

#[async_trait]
impl<F, Fut> CommandHandler for HandlerFn<F>
where
    F: Fn(Command) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Outcome> + Send,
{
    async fn handle(&self, command: &Command) -> Outcome {
        (self.0)(command.clone()).await
    }
}
