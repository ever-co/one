//! How the rest of Ever One reaches a node: the [`NodeCommands`] slot (the `compute` plugin fills
//! it with the dispatcher that finds the replica holding a node's link, decision 12a), and the
//! [`NodeSinks`] registry that receives what nodes push (events, log batches, metric batches).
//!
//! A plugin never talks to a link: it sends a [`CommandRequest`] and gets the command's answer.
//!
//! There is **no tenancy check** here: the slot is for platform code (a program, an adapter)
//! that already resolved the server through its own checks, as spec 024's
//! `TargetRegistrar::resolve` is. Surfaces never hand a person's input to it unchecked.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::ErrorCode;
use crate::frame::{Event, LogBatch, MetricBatch};
use crate::task::TaskStatus;

/// A command to send.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandRequest {
    /// The command's name ([`crate::command`]).
    pub name: String,
    /// Its payload. Never a secret value.
    pub payload: Value,
    /// The idempotency key: sending the same key again never runs the command twice.
    pub key: String,
    /// How long the caller waits for the answer; the command expires on the node at the same
    /// moment.
    pub timeout: Duration,
    /// Who asked, for the audit trail.
    pub principal: Option<String>,
    /// The confirmed plan the command belongs to ([`crate::command::Command::plan`], decision
    /// 14): a command acting outside the objects the platform created needs it.
    pub plan: Option<String>,
}

impl CommandRequest {
    /// The default wait for an answer.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// A request with the default timeout, no principal and no plan.
    #[must_use]
    pub fn new(name: impl Into<String>, payload: Value, key: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            payload,
            key: key.into(),
            timeout: Self::DEFAULT_TIMEOUT,
            principal: None,
            plan: None,
        }
    }

    /// The same request under the confirmed plan `plan`.
    #[must_use]
    pub fn under_plan(mut self, plan: impl Into<String>) -> Self {
        self.plan = Some(plan.into());
        self
    }

    /// The same request with another timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The same request on behalf of `principal`.
    #[must_use]
    pub fn on_behalf_of(mut self, principal: impl Into<String>) -> Self {
        self.principal = Some(principal.into());
        self
    }
}

/// A command's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The command was done.
    Done {
        /// What it answered.
        value: Value,
        /// The agent answered from its record of the key: the command did not run again.
        replayed: bool,
    },
    /// The command runs as a task (decision 13a): ask again with the same key, or `task.status`.
    Running(Box<TaskStatus>),
}

impl Answer {
    /// The value of a command that was done; `None` while it still runs.
    #[must_use]
    pub fn done(self) -> Option<Value> {
        match self {
            Self::Done { value, .. } => Some(value),
            Self::Running(_) => None,
        }
    }
}

/// Why a command has no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// No link to the node now (offline, or its replica is gone): the caller waits and sends the
    /// same key again.
    #[error("node {0} is unreachable")]
    Unreachable(String),
    /// The agent did not advertise this command; nothing was sent.
    #[error("the node's agent does not support `{0}`")]
    Unsupported(String),
    /// No answer arrived in time. The command may have run: send the same key again to learn.
    #[error("no answer from node {0} in time")]
    TimedOut(String),
    /// The request itself is wrong (a malformed name or key); nothing was sent.
    #[error("invalid node command: {0}")]
    Invalid(String),
    /// The agent refused the command or it failed.
    #[error("the node refused `{command}`: {code}: {message}")]
    Refused {
        /// The command.
        command: String,
        /// The agent's error code.
        code: String,
        /// The agent's message.
        message: String,
    },
    /// The dispatcher could not do its own work (storage).
    #[error("node command dispatch failed: {0}")]
    Internal(String),
    /// No dispatcher is installed (the `compute` plugin is off).
    #[error("no node command dispatcher is installed")]
    NotConfigured,
}

impl CommandError {
    /// Whether sending the same request again (same key) may succeed without anything changing
    /// on the caller's side.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Unreachable(_) | Self::TimedOut(_) => true,
            Self::Refused { code, .. } => code == ErrorCode::BUSY,
            _ => false,
        }
    }
}

/// A node's link as the dispatcher knows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LinkInfo {
    /// `ws`, `long-poll` or `offline` ([`crate::frame`] names them).
    pub mode: String,
    /// The agent's role.
    pub role: String,
    /// The agent's version.
    pub agent_version: String,
    /// The protocol version the link speaks.
    pub protocol: u16,
    /// The commands the agent advertised.
    pub commands: Vec<String>,
    /// The capability keys the agent reported.
    pub capabilities: std::collections::BTreeMap<String, Value>,
    /// When the link came up, in milliseconds since the Unix epoch.
    pub connected_at_ms: u64,
    /// Log batches the agent dropped since it started.
    pub dropped_logs: u64,
    /// Metric batches the agent dropped since it started.
    pub dropped_metrics: u64,
    /// How One knows the agent (`certificate` or `token`).
    #[serde(default)]
    pub identity: String,
}

impl LinkInfo {
    /// Whether the agent advertised `command`.
    #[must_use]
    pub fn supports(&self, command: &str) -> bool {
        self.commands.iter().any(|c| c == command)
    }
}

/// What the `compute` plugin provides behind [`NodeCommands`].
#[async_trait]
pub trait NodeDispatcher: Send + Sync {
    /// Sends a command to `server`'s agent and waits for its answer.
    ///
    /// # Errors
    /// [`CommandError`]: see each variant for what the caller may do.
    async fn send(&self, server: &str, request: CommandRequest) -> Result<Answer, CommandError>;

    /// The node's link, when one is up.
    ///
    /// # Errors
    /// [`CommandError::Internal`] on storage failures.
    async fn link(&self, server: &str) -> Result<Option<LinkInfo>, CommandError>;
}

/// The slot plugins send node commands through.
#[derive(Clone, Default)]
pub struct NodeCommands {
    inner: ever_one_core::BoundSlot<dyn NodeDispatcher>,
}

ever_one_core::single_provider_slot!(NodeCommands, inner, dyn NodeDispatcher);

impl std::fmt::Debug for NodeCommands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeCommands").finish_non_exhaustive()
    }
}

impl NodeCommands {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the dispatcher.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        dispatcher: Arc<dyn NodeDispatcher>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(dispatcher)
    }

    /// Whether a dispatcher is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn dispatcher(&self) -> Result<Arc<dyn NodeDispatcher>, CommandError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(CommandError::NotConfigured)
    }

    /// See [`NodeDispatcher::send`]. The name and the key are checked before anything is sent.
    ///
    /// # Errors
    /// [`CommandError`].
    pub async fn send(
        &self,
        server: &str,
        request: CommandRequest,
    ) -> Result<Answer, CommandError> {
        if !crate::command::valid_name(&request.name) {
            return Err(CommandError::Invalid(format!(
                "`{}` is not a command name",
                request.name.escape_debug()
            )));
        }
        if !crate::command::valid_key(&request.key) {
            return Err(CommandError::Invalid(
                "an idempotency key is 1 to 200 printable ASCII characters".into(),
            ));
        }
        self.dispatcher()?.send(server, request).await
    }

    /// See [`NodeDispatcher::link`].
    ///
    /// # Errors
    /// [`CommandError`].
    pub async fn link(&self, server: &str) -> Result<Option<LinkInfo>, CommandError> {
        self.dispatcher()?.link(server).await
    }
}

/// Receives what nodes push. Every method is called on the link's reading path: an
/// implementation hands the value to a bounded queue of its own and returns; it never waits.
pub trait NodeSink: Send + Sync {
    /// An event from `server`.
    fn event(&self, server: &str, event: &Event) {
        let _ = (server, event);
    }

    /// A batch of log lines from `server`.
    fn logs(&self, server: &str, batch: &LogBatch) {
        let _ = (server, batch);
    }

    /// A batch of samples from `server`.
    fn metrics(&self, server: &str, batch: &MetricBatch) {
        let _ = (server, batch);
    }
}

/// The sinks plugins registered (the node runtime, logs, metrics).
#[derive(Clone, Default)]
pub struct NodeSinks {
    inner: Arc<RwLock<Vec<Arc<dyn NodeSink>>>>,
}

impl std::fmt::Debug for NodeSinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeSinks")
            .field("sinks", &self.len())
            .finish()
    }
}

impl NodeSinks {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a sink.
    pub fn add(&self, sink: Arc<dyn NodeSink>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sink);
    }

    /// How many sinks are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether no sink is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn each(&self, f: impl Fn(&dyn NodeSink)) {
        let sinks = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for sink in &sinks {
            f(sink.as_ref());
        }
    }

    /// Hands an event to every sink.
    pub fn event(&self, server: &str, event: &Event) {
        self.each(|s| s.event(server, event));
    }

    /// Hands a log batch to every sink.
    pub fn logs(&self, server: &str, batch: &LogBatch) {
        self.each(|s| s.logs(server, batch));
    }

    /// Hands a metric batch to every sink.
    pub fn metrics(&self, server: &str, batch: &MetricBatch) {
        self.each(|s| s.metrics(server, batch));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;

    use super::{
        Answer, CommandError, CommandRequest, LinkInfo, NodeCommands, NodeDispatcher, NodeSink,
        NodeSinks,
    };
    use crate::frame::{LogBatch, MetricBatch};

    struct Echo(AtomicUsize);

    #[async_trait]
    impl NodeDispatcher for Echo {
        async fn send(
            &self,
            server: &str,
            request: CommandRequest,
        ) -> Result<Answer, CommandError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Answer::Done {
                value: json!({ "server": server, "name": request.name }),
                replayed: false,
            })
        }

        async fn link(&self, _server: &str) -> Result<Option<LinkInfo>, CommandError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn the_slot_checks_a_request_before_it_reaches_the_dispatcher() {
        let slot = NodeCommands::new();
        let request = CommandRequest::new("facts", json!({}), "k1");
        assert_eq!(
            slot.send("srv_1", request.clone()).await,
            Err(CommandError::NotConfigured)
        );
        let echo = Arc::new(Echo(AtomicUsize::new(0)));
        slot.install(echo.clone()).unwrap();
        assert!(slot.is_installed());
        for (name, key) in [("Facts; rm -rf /", "k1"), ("facts", ""), ("facts", "a b")] {
            let bad = CommandRequest::new(name, json!({}), key);
            assert!(matches!(
                slot.send("srv_1", bad).await,
                Err(CommandError::Invalid(_))
            ));
        }
        assert_eq!(echo.0.load(Ordering::SeqCst), 0, "nothing was sent");
        // Known-good control: a well-formed request goes through.
        assert_eq!(
            slot.send("srv_1", request).await.map(Answer::done),
            Ok(Some(json!({ "server": "srv_1", "name": "facts" })))
        );
        assert_eq!(echo.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn what_may_be_sent_again() {
        assert!(CommandError::Unreachable("srv_1".into()).retryable());
        assert!(CommandError::TimedOut("srv_1".into()).retryable());
        let refused = |code: &str| CommandError::Refused {
            command: "apply".into(),
            code: code.into(),
            message: String::new(),
        };
        assert!(refused("busy").retryable());
        assert!(!refused("invalid").retryable());
        assert!(!CommandError::Unsupported("apply".into()).retryable());
    }

    #[derive(Default)]
    struct Count {
        logs: AtomicUsize,
        metrics: AtomicUsize,
    }

    impl NodeSink for Count {
        fn logs(&self, _server: &str, batch: &LogBatch) {
            self.logs.fetch_add(batch.lines.len() + 1, Ordering::SeqCst);
        }

        fn metrics(&self, _server: &str, _batch: &MetricBatch) {
            self.metrics.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn every_sink_gets_every_batch() {
        let sinks = NodeSinks::new();
        assert!(sinks.is_empty());
        let (a, b) = (Arc::new(Count::default()), Arc::new(Count::default()));
        sinks.add(a.clone());
        sinks.add(b.clone());
        sinks.logs("srv_1", &LogBatch::default());
        sinks.metrics("srv_1", &MetricBatch::default());
        sinks.metrics("srv_1", &MetricBatch::default());
        for sink in [&a, &b] {
            assert_eq!(sink.logs.load(Ordering::SeqCst), 1);
            assert_eq!(sink.metrics.load(Ordering::SeqCst), 2);
        }
    }
}

/// What One answers when a node asks (an `ask` frame, spec 025): one handler per kind.
#[async_trait]
pub trait AskHandler: Send + Sync {
    /// The answer to `payload`, asked by `server` on its own live link. The answer travels back
    /// on that link only and is never kept.
    async fn answer(&self, server: &str, payload: &Value) -> crate::command::Outcome;
}

/// The ask handlers plugins registered (the node runtime's registry credentials, …): One's link
/// answers the kinds registered here and lists them in `welcome.asks`.
#[derive(Clone, Default)]
pub struct NodeAsks {
    inner: Arc<RwLock<std::collections::BTreeMap<String, Arc<dyn AskHandler>>>>,
}

impl std::fmt::Debug for NodeAsks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeAsks")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl NodeAsks {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers `kind` with `handler` (a later registration of the same kind replaces it).
    pub fn add(&self, kind: &str, handler: Arc<dyn AskHandler>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(kind.to_owned(), handler);
    }

    /// The handler of `kind`, if any.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn AskHandler>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(kind)
            .cloned()
    }

    /// Every kind answered, sorted.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}
