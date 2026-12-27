//! The engine handle: register definitions, start and signal programs, read them back.

use std::sync::Arc;
use std::time::Duration;

use ever_one_core::{Clock, OneError, PendingEvent, SystemClock, WorkspaceId};
use ever_one_db::PgPool;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;
use ulid::Ulid;

use crate::definition::{Definition, ErasedProgram, Program, Registry, owner_of};
use crate::hooks::{Faults, Hooks, NoHooks};
use crate::model::{
    ChildOptions, OnConflict, ProgramId, SUPERSEDE, StartOptions, Started, Status, WAKE, WaitReason,
};
use crate::store::{self, EventRow, FAR, Row, sql, topic_for, transition_data};

/// How long a worker holds a program without renewing (Q-H02-2: the provisioner's value).
pub const LEASE: Duration = Duration::from_secs(120);
/// How often a running program's lease is renewed.
pub const HEARTBEAT: Duration = Duration::from_secs(30);

pub(crate) struct Inner {
    pub(crate) pool: PgPool,
    /// Per-plugin pools (spec 010), by owner plugin id; shared by every clone of the engine.
    pub(crate) pools: Arc<std::sync::RwLock<std::collections::BTreeMap<String, PgPool>>>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) registry: Registry,
    pub(crate) worker: String,
    pub(crate) lease: Duration,
    pub(crate) heartbeat: Duration,
    pub(crate) hooks: Arc<dyn Hooks>,
    pub(crate) faults: Faults,
    /// What this process measured (decision 15); shared by every clone.
    pub(crate) measures: Arc<crate::metrics::Measures>,
    /// Whether the dead-man heartbeat is on (decision 15a); shared by every clone.
    pub(crate) heartbeat_on: Arc<std::sync::atomic::AtomicBool>,
}

/// The durable program engine (spec 023). Cheap to clone; every clone is the same worker.
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("worker", &self.inner.worker)
            .field("kinds", &self.inner.registry.kinds())
            .finish_non_exhaustive()
    }
}

/// Builds an [`Engine`].
pub struct EngineBuilder {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    worker: Option<String>,
    lease: Duration,
    heartbeat: Duration,
    hooks: Arc<dyn Hooks>,
    faults: Faults,
}

impl EngineBuilder {
    /// The clock every time decision reads (the fake clock in tests).
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// This worker's lease name (default `w_<ULID>`: a process is a worker).
    #[must_use]
    pub fn worker(mut self, id: impl Into<String>) -> Self {
        self.worker = Some(id.into());
        self
    }

    /// The lease and its heartbeat (defaults [`LEASE`] and [`HEARTBEAT`]).
    #[must_use]
    pub const fn lease(mut self, lease: Duration, heartbeat: Duration) -> Self {
        self.lease = lease;
        self.heartbeat = heartbeat;
        self
    }

    /// Fault-injection hooks (the harness's crash points).
    #[must_use]
    pub fn hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Deliberate faults for the known-good controls.
    #[must_use]
    pub const fn faults(mut self, faults: Faults) -> Self {
        self.faults = faults;
        self
    }

    /// The engine.
    #[must_use]
    pub fn build(self) -> Engine {
        Engine {
            inner: Arc::new(Inner {
                pool: self.pool,
                pools: Arc::default(),
                clock: self.clock,
                registry: Registry::default(),
                worker: self.worker.unwrap_or_else(|| format!("w_{}", Ulid::new())),
                lease: self.lease,
                heartbeat: self.heartbeat,
                hooks: self.hooks,
                faults: self.faults,
                measures: Arc::default(),
                heartbeat_on: Arc::default(),
            }),
        }
    }
}

/// What a plugin holds to start, signal and read programs (spec 023): every call runs on the
/// caller's own connection, inside its transaction. Plugins never hold the [`Engine`], whose pool
/// is the core's (under per-plugin roles it reaches tables no plugin may).
#[derive(Clone)]
pub struct Starter {
    engine: Engine,
}

impl std::fmt::Debug for Starter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Starter").finish_non_exhaustive()
    }
}

impl Starter {
    /// The starter of `engine` (the composition root hands it to plugins).
    #[must_use]
    pub fn new(engine: &Engine) -> Self {
        Self {
            engine: engine.clone(),
        }
    }

    /// Now, by the engine's clock: what a plugin times against the programs it starts (a trigger's
    /// debounce window, spec 082 / H61).
    #[must_use]
    pub fn now(&self) -> OffsetDateTime {
        self.engine.now()
    }

    /// [`Engine::start`], in the caller's transaction.
    ///
    /// # Errors
    /// As [`Engine::start`].
    pub async fn start<P: Program>(
        &self,
        conn: &mut PgConnection,
        subject: Option<&str>,
        state: &P::State,
        options: StartOptions,
    ) -> Result<Started, OneError> {
        self.engine.start::<P>(conn, subject, state, options).await
    }

    /// [`Engine::start_kind`], in the caller's transaction.
    ///
    /// # Errors
    /// As [`Engine::start`].
    pub async fn start_kind(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        subject: Option<&str>,
        state: Value,
        options: StartOptions,
    ) -> Result<Started, OneError> {
        self.engine
            .start_kind(conn, kind, subject, state, options)
            .await
    }

    /// [`Engine::signal`], in the caller's transaction.
    ///
    /// # Errors
    /// As [`Engine::signal`].
    pub async fn signal(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
        name: &str,
    ) -> Result<(), OneError> {
        self.engine.signal(conn, id, name).await
    }

    /// One program, on the caller's connection.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn get(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
    ) -> Result<Option<ProgramView>, OneError> {
        self.engine.get_on(conn, id).await
    }

    /// Several programs of `workspace`, on the caller's connection, in one query
    /// ([`Engine::get_many_on`]): one of another workspace, or an installation program, is left
    /// out.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn get_many(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        ids: &[ProgramId],
    ) -> Result<Vec<ProgramView>, OneError> {
        self.engine.get_many_on(conn, workspace, ids).await
    }

    /// [`Engine::start_keyed`], in the caller's transaction.
    ///
    /// # Errors
    /// As [`Engine::start_keyed`].
    pub async fn start_keyed(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        subject: Option<&str>,
        state: Value,
        options: StartOptions,
        request: Request<'_>,
    ) -> Result<Started, OneError> {
        self.engine
            .start_keyed(conn, kind, subject, state, options, request)
            .await
    }

    /// [`Engine::by_request`], on the caller's connection.
    ///
    /// # Errors
    /// As [`Engine::by_request`].
    pub async fn by_request(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        request: Request<'_>,
    ) -> Result<Option<ProgramView>, OneError> {
        self.engine.by_request(conn, workspace, request).await
    }

    /// [`Engine::requester_of`], on the caller's connection.
    ///
    /// # Errors
    /// As [`Engine::requester_of`].
    pub async fn requester_of(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
    ) -> Result<Option<String>, OneError> {
        self.engine.requester_of(conn, id).await
    }

    /// [`Engine::active_of`], on the caller's connection (inside its transaction: what it locked
    /// first orders it against a start).
    ///
    /// # Errors
    /// As [`Engine::active_of`].
    pub async fn active_of(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        kind: &str,
        subject: &str,
    ) -> Result<Option<ProgramView>, OneError> {
        self.engine.active_of(conn, workspace, kind, subject).await
    }
}

/// A request key and whose it is (spec 082 / H61): what an action records when it starts a program
/// for a request ([`Engine::start_keyed`]), and what finds that program again, read-only
/// ([`Engine::by_request`]). A key belongs to whoever asked: a workflow run (every step of it), or
/// a person's account; nobody finds a program under someone else's key, nor in another workspace.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The request key (a workflow step's `<run>:<step>:<attempt>`).
    pub key: &'a str,
    /// Who asked.
    pub by: &'a ever_one_core::Principal,
}

impl Request<'_> {
    /// Whose key it is, as stored (`run:wfr_…`, `account:acc_…`, `system`); `None` for a principal
    /// that has no keys of its own (nobody signed in).
    #[must_use]
    pub fn requester(&self) -> Option<String> {
        use ever_one_core::Principal;
        match self.by {
            Principal::Workflow { run, .. } => Some(format!("run:{run}")),
            Principal::System => Some("system".to_owned()),
            other => other.account().map(|a| format!("account:{a}")),
        }
    }
}

/// What a start needs, beyond the definition.
pub(crate) struct NewProgram<'a> {
    pub(crate) definition: &'a dyn ErasedProgram,
    pub(crate) subject: Option<&'a str>,
    pub(crate) state: Value,
    pub(crate) options: StartOptions,
    pub(crate) parent: Option<(&'a ProgramId, ChildOptions)>,
}

impl Engine {
    /// An engine on the system clock with default leases and no faults.
    #[must_use]
    pub fn builder(pool: PgPool) -> EngineBuilder {
        EngineBuilder {
            pool,
            clock: Arc::new(SystemClock),
            worker: None,
            lease: LEASE,
            heartbeat: HEARTBEAT,
            hooks: Arc::new(NoHooks),
            faults: Faults::default(),
        }
    }

    /// The same engine as another worker (another process, for the harness and tests): the same
    /// pool, clock and definitions, its own lease name.
    #[must_use]
    pub fn as_worker(&self, worker: impl Into<String>) -> Self {
        self.with(|i| Inner {
            worker: worker.into(),
            ..i
        })
    }

    /// The same engine with other hooks and faults (the harness).
    #[must_use]
    pub fn with_faults(&self, hooks: Arc<dyn Hooks>, faults: Faults) -> Self {
        self.with(|i| Inner { hooks, faults, ..i })
    }

    /// The same engine with another lease and heartbeat (tests of the lease itself).
    #[must_use]
    pub fn with_lease(&self, lease: Duration, heartbeat: Duration) -> Self {
        self.with(|i| Inner {
            lease,
            heartbeat,
            ..i
        })
    }

    fn with(&self, f: impl FnOnce(Inner) -> Inner) -> Self {
        let i = &self.inner;
        Self {
            inner: Arc::new(f(Inner {
                pool: i.pool.clone(),
                pools: i.pools.clone(),
                clock: i.clock.clone(),
                registry: i.registry.clone(),
                worker: i.worker.clone(),
                lease: i.lease,
                heartbeat: i.heartbeat,
                hooks: i.hooks.clone(),
                faults: i.faults,
                measures: i.measures.clone(),
                heartbeat_on: i.heartbeat_on.clone(),
            })),
        }
    }

    /// This worker's lease name.
    #[must_use]
    pub fn worker_id(&self) -> &str {
        &self.inner.worker
    }

    /// The pool the engine runs on.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    /// Now, by the engine's clock.
    #[must_use]
    pub fn now(&self) -> OffsetDateTime {
        self.inner.clock.now()
    }

    /// Registers a typed program.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a malformed kind or declaration, [`OneError::Conflict`] when the
    /// kind is already registered.
    pub fn register<P: Program>(&self, program: P) -> Result<(), OneError> {
        self.register_definition(Definition::erased(program))
    }

    /// Registers a definition.
    ///
    /// # Errors
    /// As [`Engine::register`].
    pub fn register_definition(&self, definition: Arc<dyn ErasedProgram>) -> Result<(), OneError> {
        self.inner.registry.add(definition)
    }

    /// Registers a definition a plugin contributed (`Plugin::programs`, made with
    /// [`crate::contribute`]).
    ///
    /// # Errors
    /// As [`Engine::register`], or [`OneError::Invalid`] for a definition not made by
    /// [`crate::contribute`].
    pub fn register_contributed(
        &self,
        contributed: &dyn ever_one_plugin_api::ProgramDefinition,
    ) -> Result<(), OneError> {
        let definition = crate::definition::open(contributed).ok_or_else(|| {
            OneError::invalid(format!(
                "program `{}` was not made with ever_one_programs::contribute",
                contributed.kind()
            ))
        })?;
        self.register_definition(definition)
    }

    /// Runs each plugin's programs on that plugin's own pool (per-plugin database roles, spec
    /// 010): a step's writes and its transition commit as the plugin that owns the program.
    /// Plugins not named here use the engine's pool. Every clone of this engine sees the change.
    pub fn set_plugin_pools(&self, pools: std::collections::BTreeMap<String, PgPool>) {
        *self
            .inner
            .pools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pools;
    }

    /// The pool a plugin's programs commit on.
    pub(crate) fn pool_for(&self, owner: &str) -> PgPool {
        self.inner
            .pools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(owner)
            .cloned()
            .unwrap_or_else(|| self.inner.pool.clone())
    }

    /// Every kind this engine runs.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        self.inner.registry.kinds()
    }

    /// A definition by kind.
    #[must_use]
    pub fn definition(&self, kind: &str) -> Option<Arc<dyn ErasedProgram>> {
        self.inner.registry.get(kind)
    }

    /// Starts `P` for `subject` **inside the caller's transaction** (like the outbox): the program
    /// exists only if the caller's change commits, and a worker is woken when it does.
    ///
    /// # Errors
    /// [`OneError::NotFound`] when `P` is not registered, [`OneError::Conflict`] when its group is
    /// taken for the subject and the policy is `Refuse`, or a storage failure.
    pub async fn start<P: Program>(
        &self,
        conn: &mut PgConnection,
        subject: Option<&str>,
        state: &P::State,
        options: StartOptions,
    ) -> Result<Started, OneError> {
        let state = serde_json::to_value(state)
            .map_err(|e| OneError::invalid(format!("program state: {e}")))?;
        self.start_kind(conn, P::KIND, subject, state, options)
            .await
    }

    /// Starts a program by kind, with its state as JSON.
    ///
    /// # Errors
    /// As [`Engine::start`].
    pub async fn start_kind(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        subject: Option<&str>,
        state: Value,
        options: StartOptions,
    ) -> Result<Started, OneError> {
        let definition = self
            .inner
            .registry
            .get(kind)
            .ok_or_else(|| OneError::not_found(format!("program kind `{kind}`")))?;
        self.insert(
            conn,
            NewProgram {
                definition: definition.as_ref(),
                subject,
                state,
                options,
                parent: None,
            },
        )
        .await
    }

    /// Creates the row, honouring the exclusivity group (decision 7).
    #[allow(
        clippy::too_many_lines,
        reason = "the row's columns, then the three conflict policies"
    )]
    pub(crate) async fn insert(
        &self,
        conn: &mut PgConnection,
        new: NewProgram<'_>,
    ) -> Result<Started, OneError> {
        let now = self.now();
        let spec = new.definition.spec();
        let kind = new.definition.kind();
        let group = spec.group.filter(|_| new.subject.is_some());
        let mut row = Row {
            id: ProgramId::new(),
            kind: kind.to_owned(),
            owner_plugin: owner_of(kind).to_owned(),
            subject: new.subject.map(str::to_owned),
            workspace_id: new.options.workspace.map(|w| w.to_string()),
            exclusive_group: group.map(str::to_owned),
            queued_group: None,
            active_kind: kind.to_owned(),
            label: spec.start.to_owned(),
            state: new.state,
            frames: Vec::new(),
            returned: None,
            outcome: None,
            status: Status::Running,
            wait_reason: None,
            ending: None,
            parent_id: new.parent.map(|(p, _)| p.clone()),
            parent_handles_failure: new.parent.is_some_and(|(_, o)| o.handle_failure),
            attempts: 0,
            step_seq: 0,
            signal_seq: 0,
            last_error: None,
            lease_owner: None,
            lease_until: None,
            next_run_at: now,
            label_started_at: now,
            waiting_since: None,
            wait_until: None,
            wait_window: None,
            window_end: None,
            deadline_at: spec.deadline.map(|d| now + d),
            hard_deadline_at: spec.hard_deadline.map(|d| now + d),
            overdue_sent: false,
            overdue_label: None,
            created_by: new.options.created_by.clone(),
            created_at: now,
            updated_at: now,
            ended_at: None,
        };
        let mut started = Started {
            id: row.id.clone(),
            queued: false,
            superseded: None,
        };
        if !store::insert(conn, &row).await? {
            // The group is taken for this subject.
            let group = group.unwrap_or_default();
            let subject = new.subject.unwrap_or_default();
            let active = active_in_group(conn, subject, group).await?;
            match new.options.on_conflict.unwrap_or(spec.on_conflict) {
                OnConflict::Refuse => {
                    return Err(OneError::conflict(format!(
                        "program {} already runs `{group}` for {subject}",
                        active.as_ref().map_or("?", ProgramId::as_str)
                    )));
                }
                OnConflict::Queue | OnConflict::Supersede => {
                    row.exclusive_group = None;
                    row.queued_group = Some(group.to_owned());
                    row.status = Status::Waiting;
                    row.wait_reason = Some(WaitReason::Queued);
                    row.next_run_at = FAR;
                    row.waiting_since = Some(now);
                    // The deadlines count from the promotion, not from the queue.
                    row.deadline_at = None;
                    row.hard_deadline_at = None;
                    store::insert(conn, &row).await?;
                    started.queued = true;
                }
            }
            if new.options.on_conflict.unwrap_or(spec.on_conflict) == OnConflict::Supersede {
                drop_queued(conn, subject, group, &row.id, now).await?;
                if let Some(active) = active {
                    store::bump(conn, &active, SUPERSEDE, now).await?;
                    store::notify(conn, std::slice::from_ref(&active)).await?;
                    started.superseded = Some(active);
                }
            }
        }
        let kind_of_event = if started.queued { "queued" } else { "started" };
        store::record(
            conn,
            &row.id,
            &[EventRow {
                seq: 0,
                label: row.label.clone(),
                kind: kind_of_event,
                status: row.status,
                attempt: 0,
                message: None,
                started_at: None,
            }],
            now,
        )
        .await?;
        store::publish(conn, &[transition_event(&row)]).await?;
        if !started.queued && !self.inner.faults.drop_notifications {
            store::notify(conn, std::slice::from_ref(&row.id)).await?;
        }
        Ok(started)
    }

    /// Signals `name` to a program from code (another program, a reconciler, the engine's own
    /// surfaces after their permission check): increments the semaphore and pulls the program's
    /// next run forward, in the caller's transaction (decision 5).
    ///
    /// # Errors
    /// [`OneError::NotFound`] when no program has that id, [`OneError::Invalid`] when its
    /// definition does not accept `name` or it has ended.
    pub async fn signal(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
        name: &str,
    ) -> Result<(), OneError> {
        // Locked: a queued program canceled here must not race its promotion.
        let row = store::load_locked(conn, id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("program {id}")))?;
        let accepts = name == WAKE
            || self
                .inner
                .registry
                .get(&row.kind)
                .is_some_and(|d| d.spec().accepts(name));
        if !accepts {
            return Err(OneError::invalid(format!(
                "program {id} (`{}`) does not accept the signal `{name}`",
                row.kind
            )));
        }
        if row.status.is_final() {
            return Err(OneError::invalid(format!(
                "program {id} has ended ({})",
                row.status
            )));
        }
        let now = self.now();
        if row.wait_reason == Some(WaitReason::Queued) && name == crate::model::CANCEL {
            // It never started: nothing to compensate.
            let woken = end_queued(conn, &row, "canceled", None, now).await?;
            if !self.inner.faults.drop_notifications {
                store::notify(conn, &woken).await?;
            }
            return Ok(());
        }
        if !store::bump(conn, id, name, now).await? {
            return Err(OneError::invalid(format!("program {id} has ended")));
        }
        if !self.inner.faults.drop_notifications {
            store::notify(conn, std::slice::from_ref(id)).await?;
        }
        Ok(())
    }

    /// Signals `name` on behalf of a person or key — what a surface calls once it has checked the
    /// signal's permission: [`Engine::signal`] plus an audit row `programs.signal` with the reason,
    /// in the same transaction (Q-H02-5: a `wake` that skips a maintenance window is audited with
    /// its reason).
    ///
    /// # Errors
    /// As [`Engine::signal`], or the audit write failing.
    pub async fn signal_by(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
        name: &str,
        actor: &ever_one_core::Principal,
        reason: Option<&str>,
    ) -> Result<(), OneError> {
        self.signal(conn, id, name).await?;
        let row = store::load(conn, id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("program {id}")))?;
        let mut entry = ever_one_audit::Entry::new(actor, "programs.signal")
            .target(id.to_string())
            .data(serde_json::json!({
                "signal": name,
                "kind": row.kind,
                "subject": row.subject,
                "label": row.label,
                "wait_reason": row.wait_reason.map(WaitReason::as_str),
            }));
        if let Some(reason) = reason {
            entry = entry.reason(reason);
        }
        if let Some(workspace) = row
            .workspace_id
            .as_deref()
            .and_then(|w| <ever_one_core::WorkspaceId as std::str::FromStr>::from_str(w).ok())
        {
            entry = entry.in_workspace(workspace);
        }
        ever_one_audit::record(conn, &entry).await?;
        Ok(())
    }

    /// One program, read on the caller's connection.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn get_on(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
    ) -> Result<Option<ProgramView>, OneError> {
        let Some(row) = store::load(conn, id).await? else {
            return Ok(None);
        };
        let signals = self
            .inner
            .registry
            .get(&row.kind)
            .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
            .unwrap_or_default();
        Ok(Some(ProgramView::of(&row, signals)))
    }

    /// The programs `ids` of `workspace` that exist, read on the caller's connection in one query,
    /// each as [`Engine::get_on`] reads it, in no particular order; an id with no program in
    /// `workspace` (none, another workspace's, an installation program) is left out (unlike
    /// [`Engine::get_on`], scoped). None are read for no ids.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn get_many_on(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        ids: &[ProgramId],
    ) -> Result<Vec<ProgramView>, OneError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = store::load_many(conn, &workspace.to_string(), ids).await?;
        Ok(rows
            .iter()
            .map(|row| {
                let signals = self
                    .inner
                    .registry
                    .get(&row.kind)
                    .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
                    .unwrap_or_default();
                ProgramView::of(row, signals)
            })
            .collect())
    }

    /// Starts a program for a request key **inside the caller's transaction** (spec 082 / H61), as
    /// [`Engine::start_kind`] does, and records the key so [`Engine::by_request`] finds it again.
    /// The same key again (the same requester, in the same workspace) answers the program it
    /// started, and starts nothing: one key, one program, of one kind.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a start with no workspace or a requester that has no keys (nobody
    /// signed in); [`OneError::Conflict`] when the key already started a program of another kind
    /// (never answered as if it were this one); otherwise as [`Engine::start`].
    pub async fn start_keyed(
        &self,
        conn: &mut PgConnection,
        kind: &str,
        subject: Option<&str>,
        state: Value,
        options: StartOptions,
        request: Request<'_>,
    ) -> Result<Started, OneError> {
        let workspace = options.workspace.ok_or_else(|| {
            OneError::invalid("a program started for a request key belongs to a workspace")
        })?;
        let by = request.requester().ok_or_else(|| {
            OneError::invalid(
                "only someone signed in, a run or the platform starts a program for a request key",
            )
        })?;
        if let Some(found) =
            store::by_request(conn, &workspace.to_string(), &by, request.key).await?
        {
            if found.kind != kind {
                return Err(OneError::Conflict(format!(
                    "request key `{}` already started a program of another kind",
                    request.key
                )));
            }
            return Ok(Started {
                id: found.id,
                queued: found.wait_reason == Some(WaitReason::Queued),
                superseded: None,
            });
        }
        let started = self.start_kind(conn, kind, subject, state, options).await?;
        store::set_request(conn, &started.id, &by, request.key).await?;
        Ok(started)
    }

    /// The program started for a request key (spec 082 / H61), read-only, on the caller's
    /// connection: only in `workspace` and only under the requester's own keys (a run's, or an
    /// account's), so nobody learns of another's program. `None` when no program was started for
    /// it; otherwise the program, running or ended with its result.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn by_request(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        request: Request<'_>,
    ) -> Result<Option<ProgramView>, OneError> {
        let Some(by) = request.requester() else {
            return Ok(None);
        };
        let Some(row) = store::by_request(conn, &workspace.to_string(), &by, request.key).await?
        else {
            return Ok(None);
        };
        let signals = self
            .inner
            .registry
            .get(&row.kind)
            .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
            .unwrap_or_default();
        Ok(Some(ProgramView::of(&row, signals)))
    }

    /// Whose request key program `id` was started under, as [`Request::requester`] writes it
    /// (`run:wfr_…`, `account:acc_…`, `system`), on the caller's connection: `None` for a program
    /// started without a key (a step stops only a program that is its own).
    ///
    /// # Errors
    /// A storage failure.
    pub async fn requester_of(
        &self,
        conn: &mut PgConnection,
        id: &ProgramId,
    ) -> Result<Option<String>, OneError> {
        store::requester_of(conn, id).await
    }

    /// The newest program of `kind` acting on `subject` in `workspace` that has not ended (running
    /// or waiting), on the caller's connection: what a plugin asks before it takes away what such a
    /// program still uses (spec 081: `compute` keeps a server's SSH key while a bootstrap of the
    /// server runs).
    ///
    /// # Errors
    /// A storage failure.
    pub async fn active_of(
        &self,
        conn: &mut PgConnection,
        workspace: WorkspaceId,
        kind: &str,
        subject: &str,
    ) -> Result<Option<ProgramView>, OneError> {
        let Some(row) = store::active_of(conn, &workspace.to_string(), kind, subject).await? else {
            return Ok(None);
        };
        let signals = self
            .inner
            .registry
            .get(&row.kind)
            .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
            .unwrap_or_default();
        Ok(Some(ProgramView::of(&row, signals)))
    }

    /// One program as surfaces show it.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn get(&self, id: &ProgramId) -> Result<Option<ProgramView>, OneError> {
        let mut conn = self.inner.pool.acquire().await.map_err(sql)?;
        let row = store::load(&mut conn, id).await?;
        let Some(row) = row else { return Ok(None) };
        let signals = self
            .inner
            .registry
            .get(&row.kind)
            .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
            .unwrap_or_default();
        Ok(Some(ProgramView::of(&row, signals)))
    }

    /// Programs of a workspace (`None`: the installation's), newest first.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn list(
        &self,
        workspace: Option<ever_one_core::WorkspaceId>,
        filter: &ListFilter,
    ) -> Result<Vec<ProgramView>, OneError> {
        let statuses: Vec<String> = match filter.status.as_deref() {
            None => Vec::new(),
            Some("active") => vec!["running".into(), "waiting".into()],
            Some(one) => vec![
                Status::parse(one)
                    .ok_or_else(|| OneError::invalid(format!("no status `{one}`")))?
                    .as_str()
                    .to_owned(),
            ],
        };
        let rows = sqlx::query(
            "SELECT * FROM one_program
              WHERE (($1::text IS NULL AND workspace_id IS NULL) OR workspace_id = $1)
                AND ($2::text IS NULL OR subject = $2)
                AND (cardinality($3::text[]) = 0 OR status = ANY($3))
                AND ($4::text IS NULL OR kind = $4)
              ORDER BY created_at DESC, id DESC LIMIT $5",
        )
        .bind(workspace.map(|w| w.to_string()))
        .bind(&filter.subject)
        .bind(&statuses)
        .bind(&filter.kind)
        .bind(filter.limit.unwrap_or(50).clamp(1, 200))
        .fetch_all(&self.inner.pool)
        .await
        .map_err(sql)?;
        rows.iter()
            .map(|r| {
                let row = Row::from_pg(r)?;
                let signals = self
                    .inner
                    .registry
                    .get(&row.kind)
                    .map(|d| d.spec().signals.iter().map(|s| s.name).collect())
                    .unwrap_or_default();
                Ok(ProgramView::of(&row, signals))
            })
            .collect()
    }

    /// A program's timeline, oldest first.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn events(&self, id: &ProgramId) -> Result<Vec<EventView>, OneError> {
        let rows = sqlx::query(
            "SELECT seq, label, kind, status, attempt, message, started_at, at
               FROM one_program_event WHERE program_id = $1 ORDER BY id",
        )
        .bind(id.as_str())
        .fetch_all(&self.inner.pool)
        .await
        .map_err(sql)?;
        rows.iter()
            .map(|r| {
                Ok(EventView {
                    seq: r.try_get("seq").map_err(sql)?,
                    label: r.try_get("label").map_err(sql)?,
                    kind: r.try_get("kind").map_err(sql)?,
                    status: r.try_get("status").map_err(sql)?,
                    attempt: r.try_get("attempt").map_err(sql)?,
                    message: r.try_get("message").map_err(sql)?,
                    started_at: r.try_get("started_at").map_err(sql)?,
                    at: r.try_get("at").map_err(sql)?,
                })
            })
            .collect()
    }
}

/// The active program of a group for a subject.
async fn active_in_group(
    conn: &mut PgConnection,
    subject: &str,
    group: &str,
) -> Result<Option<ProgramId>, OneError> {
    sqlx::query(
        "SELECT id FROM one_program WHERE subject = $1 AND exclusive_group = $2
            AND status IN ('running', 'waiting')",
    )
    .bind(subject)
    .bind(group)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql)?
    .map(|r| {
        r.try_get::<String, _>("id")
            .map(ProgramId::from_db)
            .map_err(sql)
    })
    .transpose()
}

/// Ends the queued programs of a group (a superseding start drops everything before it).
async fn drop_queued(
    conn: &mut PgConnection,
    subject: &str,
    group: &str,
    except: &ProgramId,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    let rows = sqlx::query(
        "SELECT * FROM one_program WHERE subject = $1 AND queued_group = $2
            AND wait_reason = 'queued' AND status = 'waiting' AND id <> $3 FOR UPDATE",
    )
    .bind(subject)
    .bind(group)
    .bind(except.as_str())
    .fetch_all(&mut *conn)
    .await
    .map_err(sql)?;
    for r in &rows {
        let row = Row::from_pg(r)?;
        // A parent woken here is found by its own claim (it is due) or by the sweep.
        end_queued(conn, &row, "superseded", Some(except), now).await?;
    }
    Ok(())
}

/// Ends a program that never left the queue (the caller holds its row lock). Returns the parent
/// to notify when this was the last child it waited for.
pub(crate) async fn end_queued(
    conn: &mut PgConnection,
    row: &Row,
    reason: &str,
    by: Option<&ProgramId>,
    now: OffsetDateTime,
) -> Result<Vec<ProgramId>, OneError> {
    let mut row = row.clone();
    row.status = Status::Canceled;
    row.wait_reason = None;
    row.queued_group = None;
    row.ended_at = Some(now);
    row.updated_at = now;
    row.outcome = Some(serde_json::json!({
        "reason": reason,
        "by": by.map(ProgramId::as_str),
    }));
    store::save(conn, &row).await?;
    store::record(
        conn,
        &row.id,
        &[EventRow {
            seq: row.step_seq,
            label: row.label.clone(),
            kind: "canceled",
            status: row.status,
            attempt: 0,
            message: Some(reason.to_owned()),
            started_at: None,
        }],
        now,
    )
    .await?;
    store::publish(conn, &[transition_event(&row)]).await?;
    let mut woken = Vec::new();
    if let Some(parent) = &row.parent_id
        && store::wake_parent(conn, parent, now).await?
    {
        woken.push(parent.clone());
    }
    Ok(woken)
}

/// The `program.transition` event of a row as it now stands (allow-listed fields only).
pub(crate) fn transition_event(row: &Row) -> PendingEvent {
    PendingEvent::new(
        topic_for(row.workspace_id.as_deref()),
        "program.transition",
        transition_data(
            &row.id,
            &row.kind,
            row.subject.as_deref(),
            &row.label,
            row.status,
            row.attempts,
        ),
    )
}

/// Which programs a listing returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    /// Only those acting on this subject.
    pub subject: Option<String>,
    /// `active` (running or waiting), or one status.
    pub status: Option<String>,
    /// Only this kind.
    pub kind: Option<String>,
    /// At most this many (1–200, default 50).
    pub limit: Option<i64>,
}

/// A program as surfaces show it: never its state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProgramView {
    /// Its id.
    pub id: ProgramId,
    /// Its (root) kind.
    pub kind: String,
    /// The plugin whose definition it runs.
    pub owner_plugin: String,
    /// What it acts on.
    pub subject: Option<String>,
    /// Its workspace (`None`: an installation program).
    pub workspace_id: Option<String>,
    /// The definition running now (a callee's, inside a call).
    pub active_kind: String,
    /// The step it is at.
    pub label: String,
    /// Where it is.
    pub status: Status,
    /// Why it waits.
    pub wait_reason: Option<WaitReason>,
    /// The status compensation is running for.
    pub ending: Option<Status>,
    /// Failed tries of the current step.
    pub attempts: i32,
    /// The last error a step reported.
    pub last_error: Option<String>,
    /// Its parent.
    pub parent_id: Option<ProgramId>,
    /// Its outcome (or failure reason), once ended.
    pub outcome: Option<Value>,
    /// When it runs next.
    #[serde(with = "time::serde::rfc3339")]
    pub next_run_at: OffsetDateTime,
    /// Its soft deadline.
    #[serde(with = "time::serde::rfc3339::option")]
    pub deadline_at: Option<OffsetDateTime>,
    /// Its hard deadline.
    #[serde(with = "time::serde::rfc3339::option")]
    pub hard_deadline_at: Option<OffsetDateTime>,
    /// The signals it accepts.
    pub signals: Vec<&'static str>,
    /// Who started it.
    pub created_by: Option<String>,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last change.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// When it ended.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
}

impl ProgramView {
    pub(crate) fn of(row: &Row, signals: Vec<&'static str>) -> Self {
        Self {
            id: row.id.clone(),
            kind: row.kind.clone(),
            owner_plugin: row.owner_plugin.clone(),
            subject: row.subject.clone(),
            workspace_id: row.workspace_id.clone(),
            active_kind: row.active_kind.clone(),
            label: row.label.clone(),
            status: row.status,
            wait_reason: row.wait_reason,
            ending: row.ending,
            attempts: row.attempts,
            last_error: row.last_error.clone(),
            parent_id: row.parent_id.clone(),
            outcome: row.outcome.clone(),
            next_run_at: row.next_run_at,
            deadline_at: row.deadline_at,
            hard_deadline_at: row.hard_deadline_at,
            signals,
            created_by: row.created_by.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            ended_at: row.ended_at,
        }
    }
}

/// One timeline row (the console's step list).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventView {
    /// The step counter when it happened.
    pub seq: i64,
    /// The label.
    pub label: String,
    /// What happened: `started`, `next`, `wait`, `retry`, `human`, `call`, `return`, `done`,
    /// `failed`, `canceled`, `overdue`, `recovered`, `queued`, `promoted`.
    pub kind: String,
    /// The program's status after it.
    pub status: String,
    /// The try of the step.
    pub attempt: i32,
    /// The error or reason, if any.
    pub message: Option<String>,
    /// When the step began.
    #[serde(with = "time::serde::rfc3339::option")]
    pub started_at: Option<OffsetDateTime>,
    /// When it was recorded.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}
