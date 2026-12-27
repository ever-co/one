//! The target directory (spec 024 decision 7b): how an adapter plugin (Kubernetes, VM hosts)
//! registers its targets and its in-target agents without depending on the `compute` plugin,
//! which owns the registry and fills this slot.
//!
//! The provider writes in its own transaction and the caller stores the id it gets back: under
//! per-plugin database roles (spec 010) a caller's connection cannot write the registry's tables,
//! so the slot takes no connection (the same rule as the resource model's `Releases` slot).

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde_json::Value;

use super::{Capabilities, IdempotencyKey, TargetError, TargetHealth, TargetKind, TargetRow};

/// A target to register.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetDraft {
    /// The owning workspace; `None` for a platform target.
    pub workspace: Option<WorkspaceId>,
    /// The kind.
    pub kind: TargetKind,
    /// The name, unique in its scope.
    pub name: String,
    /// `key=value` labels.
    pub labels: BTreeMap<String, String>,
    /// The kind's own settings. Never a secret value.
    pub config: Value,
    /// What the adapter found the target can do.
    pub capabilities: Capabilities,
    /// Who registers it.
    pub created_by: Option<AccountId>,
}

impl TargetDraft {
    /// A draft with no labels, empty settings and no capabilities.
    #[must_use]
    pub fn new(workspace: Option<WorkspaceId>, kind: TargetKind, name: impl Into<String>) -> Self {
        Self {
            workspace,
            kind,
            name: name.into(),
            labels: BTreeMap::new(),
            config: Value::Object(serde_json::Map::new()),
            capabilities: Capabilities::default(),
            created_by: None,
        }
    }
}

/// What an adapter found its target to be, written back to the registry (spec H07: a cluster's
/// discovery). The registry announces the change when the health moved.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetReport {
    /// Reachable and working, or not.
    pub health: TargetHealth,
    /// What the target can do now.
    pub capabilities: Capabilities,
    /// What it has room for (the kind's own shape).
    pub capacity: Value,
}

impl TargetReport {
    /// A report of `health` with these capabilities and no stated capacity.
    #[must_use]
    pub fn new(health: TargetHealth, capabilities: Capabilities) -> Self {
        Self {
            health,
            capabilities,
            capacity: Value::Object(serde_json::Map::new()),
        }
    }
}

/// What an in-target agent is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentRole {
    /// The node agent of one server (spec H04).
    Node,
    /// The agent inside an attached cluster (spec H07).
    Cluster,
    /// The agent of a VM host (spec H31).
    VmHost,
}

impl AgentRole {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Cluster => "cluster",
            Self::VmHost => "vm-host",
        }
    }
}

/// A token an agent enrolls with, valid once. It is shown to the person installing the agent and
/// never stored in the clear; `Debug` does not print it.
#[derive(Clone, PartialEq, Eq)]
pub struct SingleUseToken(String);

impl SingleUseToken {
    /// Wraps a freshly issued token.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The token's text, for the one place that hands it out.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SingleUseToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SingleUseToken(…)")
    }
}

/// Who a command to an agent is sent for, and under which confirmed plan (spec 025 / H04
/// decision 14): what [`AgentChannel::call_for`] adds to [`AgentChannel::call`]. Later specs add
/// fields; build one with [`CallContext::new`] and the `with_*` methods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallContext {
    /// Who asked (an account id, or `system`), for the audit line the agent writes.
    pub principal: Option<String>,
    /// The id of the plan the person confirmed: a command that acts outside the objects the
    /// platform created (spec 080 / H59 `adopted.*`) needs it.
    pub plan: Option<String>,
    /// How long to wait for the answer (the channel's own default when `None`).
    pub timeout: Option<Duration>,
}

impl CallContext {
    /// No principal, no plan, the channel's default wait.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The same context on behalf of `principal`.
    #[must_use]
    pub fn with_principal(mut self, principal: impl Into<String>) -> Self {
        self.principal = Some(principal.into());
        self
    }

    /// The same context under the confirmed plan `plan`.
    #[must_use]
    pub fn with_plan(mut self, plan: impl Into<String>) -> Self {
        self.plan = Some(plan.into());
        self
    }

    /// The same context with another wait for the answer.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Why [`AgentChannel::call_for`] has no answer: the target's error, or the agent's own refusal
/// with its error code kept (`forbidden`, `invalid`, `not_found`, `failed`, `unsupported`, …).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentCallError {
    /// The link's or the target's error: unreachable, no answer in time, a command the agent does
    /// not have ([`TargetError::Unsupported`]: the agent does not advertise it, being too old or
    /// having it turned off; a command it has and cannot carry out for this object is a
    /// [`AgentCallError::Refused`] with the code `unsupported`).
    #[error(transparent)]
    Target(#[from] TargetError),
    /// The command was sent and no answer came in time (or the link went while it was out): it
    /// may have run. Sending the same key again learns its outcome from the agent's record.
    #[error("sent, and not confirmed in time: {0}")]
    Unconfirmed(String),
    /// The agent refused the command or it failed there.
    #[error("the agent refused: {code}: {message}")]
    Refused {
        /// The agent's error code (spec 025's `ErrorCode`).
        code: String,
        /// The agent's sentence for a person.
        message: String,
    },
}

/// The command channel to a target's agent (spec H04 owns the link and grows this): one command,
/// one answer, idempotent by key.
#[async_trait]
pub trait AgentChannel: Send + Sync {
    /// Whether the agent is connected now.
    fn connected(&self) -> bool;

    /// Sends `command` with `payload` and waits for the agent's answer.
    ///
    /// # Errors
    /// [`TargetError::Unreachable`] when the agent is offline; the agent's own refusal.
    async fn call(
        &self,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
    ) -> Result<Value, TargetError>;

    /// Sends `command` like [`AgentChannel::call`], on behalf of `cx.principal` and under the
    /// confirmed plan `cx.plan`, and keeps the agent's error code when it refuses. The default
    /// sends a plain [`AgentChannel::call`] (no principal, no plan: an agent that needs a plan
    /// refuses), for channels that cannot carry them.
    ///
    /// # Errors
    /// [`AgentCallError::Target`] for the link's errors; [`AgentCallError::Refused`] for the
    /// agent's own refusal, from a channel that keeps its code.
    async fn call_for(
        &self,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
        cx: &CallContext,
    ) -> Result<Value, AgentCallError> {
        let _ = cx;
        self.call(command, payload, key)
            .await
            .map_err(AgentCallError::Target)
    }
}

/// The most targets one [`TargetRegistrar::list`] answers.
pub const MAX_LISTED_TARGETS: usize = 500;

/// One target of a workspace's listing ([`TargetRegistrar::list`]): the row, and whether its
/// agent is linked to the platform now (a command can be sent to it).
#[derive(Debug, Clone, PartialEq)]
pub struct ListedTarget {
    /// The target as the registry holds it.
    pub row: TargetRow,
    /// Its agent (a node's server agent) is linked now. `false` for a kind without an agent.
    pub linked: bool,
}

/// A live link to a target's agent.
pub type AgentLink = Arc<dyn AgentChannel>;

/// What the `compute` plugin provides behind [`TargetDirectory`].
#[async_trait]
pub trait TargetRegistrar: Send + Sync {
    /// Registers a target and returns its id (`tgt_<ULID>`). Registering the same scope, kind
    /// and name again returns the existing target's id: the provider commits on its own, so an
    /// adapter that crashed before it stored the id simply asks again.
    ///
    /// # Errors
    /// [`OneError::Conflict`] when the name is taken in the scope by a target of another kind;
    /// storage failures.
    async fn create(&self, draft: TargetDraft) -> Result<String, OneError>;

    /// Removes a target this adapter registered (it is tombstoned; a target that is already gone
    /// is a success). What still runs there is the adapter's to remove first.
    ///
    /// # Errors
    /// Storage failures.
    async fn remove(&self, target: &str) -> Result<(), OneError>;

    /// Issues the token an agent of `target` enrolls with.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown target; storage failures.
    async fn issue_agent_enrollment(
        &self,
        target: &str,
        role: AgentRole,
    ) -> Result<SingleUseToken, OneError>;

    /// The link to `target`'s agent, when one is connected.
    ///
    /// # Errors
    /// Storage failures.
    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError>;

    /// Records what an adapter found `target` to be: its health, capabilities and capacity
    /// (spec H07: a cluster's discovery). Only for a target the adapter registered.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown or removed target; [`OneError::NotConfigured`] from
    /// a registry that does not record reports; storage failures.
    async fn report(&self, target: &str, report: TargetReport) -> Result<(), OneError> {
        let _ = (target, report);
        Err(OneError::NotConfigured(
            "this target registry does not record adapter reports".into(),
        ))
    }

    /// The target as the registry holds it now (facts, capabilities, health), for a platform
    /// caller that already knows it may use it: a program resolving a placement it validated.
    /// There is no tenancy check here; surfaces go through the registry's own actions.
    ///
    /// # Errors
    /// Storage failures.
    async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        let _ = target;
        Ok(None)
    }

    /// The node target of `server` (a server of the registry, `srv_…`) as the registry holds it
    /// now, when it has one that is not removed: for a platform caller that heard from the server's
    /// agent (spec 080: the agent said what runs there changed). No tenancy check, as
    /// [`Self::resolve`]. The default answers none, for a registry without servers.
    ///
    /// # Errors
    /// Storage failures.
    async fn of_server(&self, server: &str) -> Result<Option<TargetRow>, OneError> {
        let _ = server;
        Ok(None)
    }

    /// The targets `workspace` owns (of `kind`, or of every kind), by name, at most
    /// [`MAX_LISTED_TARGETS`], each with whether its agent is linked now. Platform targets and
    /// targets offered to the workspace are not its own and are not listed. The default answers
    /// none, for a registry that cannot list.
    ///
    /// # Errors
    /// Storage failures.
    async fn list(
        &self,
        workspace: WorkspaceId,
        kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        let _ = (workspace, kind);
        Ok(Vec::new())
    }
}

/// Something that places work on targets and can say what a target still holds for it (the
/// `resources` plugin: the resources and environment defaults placed there).
#[async_trait]
pub trait TargetUser: Send + Sync {
    /// What this user still has on `target`, as short phrases for a person (`3 resources`), or
    /// nothing. Across every workspace: the registry asks before it removes a target.
    ///
    /// # Errors
    /// Storage failures.
    async fn uses(&self, target: &str) -> Result<Vec<String>, OneError>;
}

/// Who uses the targets: every plugin that places work registers here, and the registry asks
/// before it removes a target (spec 024 / H03 decision 9: a target is not removed from under what
/// runs on it).
#[derive(Clone, Default)]
pub struct TargetUsage {
    inner: Arc<RwLock<Vec<Arc<dyn TargetUser>>>>,
}

impl std::fmt::Debug for TargetUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetUsage").finish_non_exhaustive()
    }
}

impl TargetUsage {
    /// Nobody registered.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a user of targets.
    pub fn register(&self, user: Arc<dyn TargetUser>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(user);
    }

    /// What every registered user still has on `target`; empty when it is free.
    ///
    /// # Errors
    /// A user's storage failure: an unknown answer is never read as "free".
    pub async fn of(&self, target: &str) -> Result<Vec<String>, OneError> {
        let users = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut all = Vec::new();
        for user in users {
            all.extend(user.uses(target).await?);
        }
        Ok(all)
    }
}

/// The slot the `compute` plugin fills.
#[derive(Clone, Default)]
pub struct TargetDirectory {
    inner: ever_one_core::BoundSlot<dyn TargetRegistrar>,
}

ever_one_core::single_provider_slot!(TargetDirectory, inner, dyn TargetRegistrar);

impl std::fmt::Debug for TargetDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetDirectory").finish_non_exhaustive()
    }
}

impl TargetDirectory {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the registrar.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        registrar: Arc<dyn TargetRegistrar>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(registrar)
    }

    /// Whether a registrar is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn registrar(&self) -> Result<Arc<dyn TargetRegistrar>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no target registry is installed".into()))
    }

    /// Registers a target.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `compute` plugin; the registrar's.
    pub async fn create(&self, draft: TargetDraft) -> Result<String, OneError> {
        self.registrar()?.create(draft).await
    }

    /// Removes a target.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `compute` plugin; the registrar's.
    pub async fn remove(&self, target: &str) -> Result<(), OneError> {
        self.registrar()?.remove(target).await
    }

    /// Issues an agent's enrollment token.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `compute` plugin; the registrar's.
    pub async fn issue_agent_enrollment(
        &self,
        target: &str,
        role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        self.registrar()?.issue_agent_enrollment(target, role).await
    }

    /// The target as the registry holds it now; `None` for an unknown or removed target, and
    /// without a registrar. See [`TargetRegistrar::resolve`]: no tenancy check.
    ///
    /// # Errors
    /// The registrar's.
    pub async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        match self.registrar() {
            Ok(r) => r.resolve(target).await,
            Err(_) => Ok(None),
        }
    }

    /// The node target of `server`; `None` without one, and without a registrar. See
    /// [`TargetRegistrar::of_server`]: no tenancy check.
    ///
    /// # Errors
    /// The registrar's.
    pub async fn of_server(&self, server: &str) -> Result<Option<TargetRow>, OneError> {
        match self.registrar() {
            Ok(r) => r.of_server(server).await,
            Err(_) => Ok(None),
        }
    }

    /// Records an adapter's report on a target.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without the `compute` plugin; the registrar's.
    pub async fn report(&self, target: &str, report: TargetReport) -> Result<(), OneError> {
        self.registrar()?.report(target, report).await
    }

    /// The link to a target's agent. Without a registrar no agent is linked.
    ///
    /// # Errors
    /// The registrar's.
    pub async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        match self.registrar() {
            Ok(r) => r.link(target).await,
            Err(_) => Ok(None),
        }
    }

    /// The targets `workspace` owns, of `kind` or of every kind (see
    /// [`TargetRegistrar::list`]). Without a registrar there are none.
    ///
    /// # Errors
    /// The registrar's.
    pub async fn list(
        &self,
        workspace: WorkspaceId,
        kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        match self.registrar() {
            Ok(r) => r.list(workspace, kind).await,
            Err(_) => Ok(Vec::new()),
        }
    }
}
