//! A fixture over `ProgramHarness` (feature `harness`): the `flows.run` program on real Postgres
//! with the fake clock and crash injection, a workspace with its owner, and the plugin's own
//! operations (save, run, cancel, replay, approve, reads) called as the surfaces call them. For
//! this crate's crash and run tests (spec 082); never in the product binary.

use std::sync::Arc;

use ever_one_core::{AccountId, Event, OneError, Principal, SessionId, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_flow_api::{FlowSteps, FlowTemplates, FlowTriggers, Holds};
use ever_one_plugin_api::{ActionContext, ActionRegistry, MigrationSet};
use ever_one_programs::Starter;
use ever_one_programs::harness::ProgramHarness;
use ever_one_secrets_api::config::ConfigResolver;
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;
use serde_json::Value;

use crate::run::{RunProgram, StepLimits};
use crate::save::SaveInput;
use crate::{Deps, MIGRATIONS, engine_kinds, kinds, runs, save};

/// The permission tokens the fixture's catalog knows besides the plugin's own (what scripted
/// kinds may require).
pub const TEST_PERMISSIONS: &[&str] = &["test:run"];

/// The phases' budgets after [`Fixture::short_steps`]: a start and a poll get five seconds each,
/// enough to reach the kind on a loaded machine.
const SHORT_BUDGETS: &[(&str, std::time::Duration)] = &[
    ("call", std::time::Duration::from_secs(5)),
    ("poll", std::time::Duration::from_secs(5)),
];

/// A workspace with its owner, the plugin's dependencies on the harness's database, and its
/// operations.
pub struct Fixture {
    deps: Deps,
    empty_config: ConfigResolver,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Its owner.
    pub owner: AccountId,
}

#[allow(clippy::needless_pass_by_value, reason = "a map_err adapter")]
fn sql(e: sqlx::Error) -> OneError {
    OneError::Internal(e.to_string())
}

impl Fixture {
    /// Migrates the harness's database for accounts, teams and workflows, and makes a workspace
    /// with its owner.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn new(h: &ProgramHarness) -> Result<Self, OneError> {
        let pool = h.pool().clone();
        for set in [
            ever_one_auth::migration_set(),
            ever_one_tenancy::migration_set(),
            MigrationSet {
                schema: "p_flows",
                migrations: MIGRATIONS,
            },
        ] {
            ever_one_db::apply(&pool, &set).await?;
        }
        let owner = AccountId::new();
        sqlx::query("INSERT INTO one_accounts (id, name) VALUES ($1, 'owner')")
            .bind(owner.to_string())
            .execute(&pool)
            .await
            .map_err(sql)?;
        let mut conn = pool.acquire().await.map_err(sql)?;
        let workspace =
            ever_one_tenancy::workspaces::create(&mut conn, owner, "Flows harness", false).await?;
        drop(conn);
        let tokens: Vec<&str> = crate::MANIFEST
            .permissions
            .iter()
            .chain(TEST_PERMISSIONS)
            .copied()
            .collect();
        let key = ever_one_crypto::generate_key_spec("k1")
            .map_err(|e| OneError::Internal(e.to_string()))?;
        let deps = Deps {
            tenancy: TenancyAuthorizer::new(pool.clone(), Arc::new(Catalog::new(tokens))),
            pool,
            actions: ActionRegistry::new(),
            sealer: Arc::new(
                Sealer::from_spec(&key).map_err(|e| OneError::Internal(e.to_string()))?,
            ),
            steps: FlowSteps::new(),
            triggers: FlowTriggers::new(),
            templates: FlowTemplates::new(),
            holds: Holds::new(),
            starter: Starter::new(&h.worker("flows")),
            // An empty slot: a test installs a resolver to see redaction (`Fixture::config`).
            config: Some(ConfigResolver::new()),
            filters: crate::env::FilterCache::default(),
            max_runs: i64::from(crate::MAX_CONCURRENT_RUNS),
            limits: StepLimits::DEFAULT,
            redact: crate::values::RedactLimits::DEFAULT,
        };
        engine_kinds::register(&deps.steps);
        kinds::register(&deps.triggers);
        // The plugin's own actions, for the save-time checks that read (`run_workflow`'s depth).
        deps.actions.register(crate::actions::all(&deps));
        Ok(Self {
            deps,
            empty_config: ConfigResolver::new(),
            workspace,
            owner,
        })
    }

    /// Shortens the run program's phases; call it before [`Fixture::register`]. A step's start
    /// (`call`) and each poll get five seconds, and a phase that fails for now is tried
    /// `attempts` times (a start or a poll past its budget, without loading
    /// the machine).
    pub fn short_steps(&mut self, attempts: u32) {
        self.deps.limits = StepLimits {
            budgets: SHORT_BUDGETS,
            attempts,
        };
    }

    /// Bounds the step filters' redactors; call it before [`Fixture::register`]: what one
    /// may be built from, and how long reading and building one part of a filter may take.
    pub fn redact_limits(
        &mut self,
        budget: ever_one_secrets_api::redact::Budget,
        deadline: std::time::Duration,
    ) {
        self.deps.redact = crate::values::RedactLimits { budget, deadline };
    }

    /// The configuration resolver slot (install a fake one to see what step logs keep).
    #[must_use]
    pub fn config(&self) -> &ConfigResolver {
        // `Fixture::new` always fills it.
        self.deps.config.as_ref().unwrap_or(&self.empty_config)
    }

    /// Forgets the log filters of running steps, as a restarted process has none.
    pub fn forget_log_filters(&self) {
        self.deps.filters.clear();
    }

    /// The queries made so far to find what runs' filters know the resources of.
    #[must_use]
    pub fn target_queries(&self) -> u64 {
        self.deps.filters.target_queries()
    }

    /// The steps' outputs read so far to find what runs' filters know the resources of, a row
    /// for each step of a run.
    #[must_use]
    pub fn target_outputs(&self) -> u64 {
        self.deps.filters.target_outputs()
    }

    /// The pages of workspaces' secret values read so far (a redactor still holding reads
    /// none).
    #[must_use]
    pub fn workspace_pages(&self) -> u64 {
        self.deps.filters.workspace_pages()
    }

    /// What a step's filter for the resources `on` keeps of `text` as a reason: its resources' part
    /// kept under `key`, read again when `fresh` (after a kind started); the reason's marker when
    /// it is withheld.
    pub async fn filtered(&self, on: &[&str], key: &str, fresh: bool, text: &str) -> String {
        let targets: Vec<ever_one_flow_api::Target> = on
            .iter()
            .map(|id| ever_one_flow_api::Target::Resource((*id).to_owned()))
            .collect();
        crate::env::run_filter(&self.deps, self.workspace, &targets, key, fresh)
            .await
            .reason(text)
    }

    /// [`Self::filtered`] for `targets` of any kind, in `workspace` (whose builds they are, and
    /// what a part past its budget tells).
    pub async fn filtered_on(
        &self,
        workspace: WorkspaceId,
        targets: &[ever_one_flow_api::Target],
        key: &str,
        fresh: bool,
        text: &str,
    ) -> String {
        crate::env::run_filter(&self.deps, workspace, targets, key, fresh)
            .await
            .reason(text)
    }

    /// The builds of filters' resources parts going on now, some past the deadline of the use
    /// that began them.
    #[must_use]
    pub fn filter_builds_going(&self) -> u64 {
        self.deps.filters.going()
    }

    /// Builds the workspace's redactor, or reuses it, as a step's filter does.
    ///
    /// # Errors
    /// The resolver's.
    pub async fn workspace_redactor(&self) -> Result<(), OneError> {
        self.deps
            .filters
            .workspace_redactor(
                self.config(),
                &self.deps.pool,
                self.workspace,
                self.deps.redact,
            )
            .await
    }

    /// The step kinds slot (register scripted kinds here).
    #[must_use]
    pub fn steps(&self) -> &FlowSteps {
        &self.deps.steps
    }

    /// The actions steps invoke (register the action a scripted action kind calls here).
    #[must_use]
    pub fn actions(&self) -> &ActionRegistry {
        &self.deps.actions
    }

    /// Registers the `flows.run`, `flows.watch`, `flows.fire` and `flows.inbox` programs with `h`
    /// (and with every restart of it, which shares the registry).
    ///
    /// # Errors
    /// A kind registered twice.
    pub fn register(&self, h: &ProgramHarness) -> Result<(), OneError> {
        h.register(RunProgram(self.deps.clone()))?;
        h.register(crate::watch::WatchProgram(self.deps.clone()))?;
        h.register(crate::triggers::FireProgram(self.deps.clone()))?;
        h.register(crate::inbox::InboxProgram(self.deps.clone()))
    }

    /// Hands `event` to the trigger consumer, as the outbox worker does (at least once), then takes
    /// the inbox of each workspace it names at once, as their `flows.inbox` programs would:
    /// what waits there from before too, without waiting for a retry's time.
    ///
    /// # Errors
    /// Storage failures, and a firing's failure that may clear (its event stays in the inbox).
    pub async fn deliver(&self, event: &Event) -> Result<(), OneError> {
        crate::inbox::record(&self.deps, event).await?;
        for (workspace, _) in crate::inbox::workspaces(&self.deps, event) {
            crate::inbox::take_now(&self.deps, workspace).await?;
        }
        Ok(())
    }

    /// Hands `event` to the trigger consumer only: it is recorded in its workspaces'
    /// inboxes, and their `flows.inbox` programs take it when the engine runs them.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn record(&self, event: &Event) -> Result<(), OneError> {
        crate::inbox::record(&self.deps, event).await.map(|_| ())
    }

    /// One pass of the job `flows.schedule_due`, as a worker runs it but with time enough
    /// for a debug build on a busy machine (ten minutes, not [`crate::schedule::PASS_BUDGET`]):
    /// what came of each due schedule, in order (`run`, `duplicate`, `skipped`, `ignored`, …).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn schedule_due(&self) -> Result<Vec<&'static str>, OneError> {
        self.schedule_due_within(Self::PASS).await
    }

    /// Time enough for a pass of a test.
    const PASS: std::time::Duration = std::time::Duration::from_secs(600);

    /// One pass of `flows.schedule_due` that stops once `budget` is spent (one row at least).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn schedule_due_within(
        &self,
        budget: std::time::Duration,
    ) -> Result<Vec<&'static str>, OneError> {
        Ok(crate::schedule::due_within(&self.deps, budget)
            .await?
            .iter()
            .map(runs::Launched::name)
            .collect())
    }

    /// One pass of `flows.schedule_due` that stops once `budget` is spent (one row at least): the
    /// workspace of each run it started or recorded, in the order it fired them (a time answered
    /// `ignored` records none).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn schedule_due_workspaces(
        &self,
        budget: std::time::Duration,
    ) -> Result<Vec<String>, OneError> {
        let mut out = Vec::new();
        for launched in crate::schedule::due_within(&self.deps, budget).await? {
            let run = match launched {
                runs::Launched::Run { run, .. }
                | runs::Launched::Skipped { run, .. }
                | runs::Launched::Refused { run, .. }
                | runs::Launched::Duplicate { run } => run,
                runs::Launched::Ignored(_) => continue,
            };
            out.push(
                sqlx::query_scalar("SELECT workspace_id FROM p_flows.runs WHERE id = $1")
                    .bind(&run)
                    .fetch_one(&self.deps.pool)
                    .await
                    .map_err(sql)?,
            );
        }
        Ok(out)
    }

    /// Runs the plugin's action `name` as `who`, as REST and MCP run it once its permission is
    /// checked: what it answers.
    ///
    /// # Errors
    /// What the action refuses; no such action.
    pub async fn act(&self, who: &Principal, name: &str, input: Value) -> Result<Value, OneError> {
        let action = crate::actions::all(&self.deps)
            .into_iter()
            .find(|a| a.name() == name)
            .ok_or_else(|| OneError::not_found(format!("action `{name}`")))?;
        action.run(&self.cx(who), input).await
    }

    /// The next time `workflow`'s first schedule trigger fires (`None`: it does not).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn next_fire(
        &self,
        workflow: &str,
    ) -> Result<Option<time::OffsetDateTime>, OneError> {
        let next: Option<Option<time::OffsetDateTime>> = sqlx::query_scalar(
            "SELECT next_fire_at FROM p_flows.triggers
              WHERE workflow_id = $1 AND cron IS NOT NULL ORDER BY idx LIMIT 1",
        )
        .bind(workflow)
        .fetch_optional(&self.deps.pool)
        .await
        .map_err(sql)?;
        Ok(next.flatten())
    }

    /// The same workspace as a second server process sees it: what every process has alike (the
    /// registered kinds, the database, the engine's clock) and nothing a process keeps for itself.
    #[must_use]
    pub fn second_process(&self) -> Self {
        let mut deps = self.deps.clone();
        deps.filters = crate::env::FilterCache::default();
        Self {
            deps,
            empty_config: ConfigResolver::new(),
            workspace: self.workspace,
            owner: self.owner,
        }
    }

    /// The hooks of `workflow`'s webhook triggers: `(trigger index, hook id)`, in order.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn hooks(&self, workflow: &str) -> Result<Vec<(i32, String)>, OneError> {
        sqlx::query_as(
            "SELECT trigger_idx, id FROM p_flows.hooks WHERE workflow_id = $1 ORDER BY trigger_idx",
        )
        .bind(workflow)
        .fetch_all(&self.deps.pool)
        .await
        .map_err(sql)
    }

    /// Reveals a hook's secret as `who`, as `POST /v1/flows/{workflow}/hooks/{hook}/secret` does.
    ///
    /// # Errors
    /// The reveal's refusal.
    pub async fn reveal(
        &self,
        who: &Principal,
        workflow: &str,
        hook: &str,
    ) -> Result<Value, OneError> {
        crate::hooks::reveal(&self.deps, who, self.workspace, workflow, hook).await
    }

    /// Rotates a hook's secret as `who` (`flows.hooks.rotate`).
    ///
    /// # Errors
    /// The rotation's refusal.
    pub async fn rotate(
        &self,
        who: &Principal,
        workflow: &str,
        hook: &str,
    ) -> Result<Value, OneError> {
        crate::hooks::rotate(&self.deps, who, self.workspace, workflow, hook).await
    }

    /// One call to a hook's address from `addr`, as `POST /v1/hooks/flows/{hook}` makes it,
    /// with the headers `X-Ever-Timestamp`, `X-Ever-Signature-256` and `X-Ever-Delivery`: the
    /// status and the body it answers.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn call_hook(
        &self,
        hook: &str,
        addr: &str,
        [timestamp, signature, delivery]: [Option<&str>; 3],
        body: &[u8],
    ) -> Result<(u16, Value), OneError> {
        let call = crate::hooks::Call {
            timestamp: timestamp.map(str::to_owned),
            signature: signature.map(str::to_owned),
            delivery: delivery.map(str::to_owned),
        };
        Ok(crate::hooks::called(&self.deps, hook, addr, &call, body)
            .await?
            .answer())
    }

    /// Whether the trigger consumer wants events of `event_type`.
    #[must_use]
    pub fn wants(&self, event_type: &str) -> bool {
        use ever_one_plugin_api::EventConsumer as _;
        crate::triggers::TriggerConsumer(self.deps.clone()).wants(event_type)
    }

    /// The hold providers slot (register a scripted hold here).
    #[must_use]
    pub fn holds(&self) -> &Holds {
        &self.deps.holds
    }

    /// A signed-in principal of `account`.
    #[must_use]
    pub fn person(account: AccountId) -> Principal {
        Principal::Account {
            account,
            session: SessionId::new(),
        }
    }

    /// The owner, signed in.
    #[must_use]
    pub fn owner_principal(&self) -> Principal {
        Self::person(self.owner)
    }

    /// A new member of the workspace with `role`.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn member(&self, role: &str) -> Result<AccountId, OneError> {
        let account = AccountId::new();
        sqlx::query("INSERT INTO one_accounts (id, name) VALUES ($1, 'member')")
            .bind(account.to_string())
            .execute(&self.deps.pool)
            .await
            .map_err(sql)?;
        self.set_role(account, role).await?;
        Ok(account)
    }

    /// An API key of `account` in the workspace limited to `scopes` (none: everything its role
    /// may do), as the principal that uses it.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn api_key(
        &self,
        account: AccountId,
        scopes: &[&str],
    ) -> Result<Principal, OneError> {
        let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
        let mut conn = self.deps.pool.acquire().await.map_err(sql)?;
        let issued = ever_one_auth::api_keys::issue(
            &mut conn,
            account,
            self.workspace,
            "test",
            &scopes,
            None,
            None,
        )
        .await?;
        Ok(Principal::ApiKey {
            account,
            workspace: self.workspace,
            key: issued.id,
            team_sso: false,
        })
    }

    /// Revokes the API key `principal` uses.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn revoke(&self, principal: &Principal) -> Result<(), OneError> {
        if let Principal::ApiKey { key, .. } = principal {
            sqlx::query("UPDATE one_api_keys SET revoked_at = now() WHERE id = $1")
                .bind(key)
                .execute(&self.deps.pool)
                .await
                .map_err(sql)?;
        }
        Ok(())
    }

    /// Removes `account` from the workspace.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn remove(&self, account: AccountId) -> Result<(), OneError> {
        sqlx::query("DELETE FROM one_memberships WHERE workspace_id = $1 AND account_id = $2")
            .bind(self.workspace.to_string())
            .bind(account.to_string())
            .execute(&self.deps.pool)
            .await
            .map_err(sql)?;
        Ok(())
    }

    /// Gives `account` `role` in the workspace.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn set_role(&self, account: AccountId, role: &str) -> Result<(), OneError> {
        let mut conn = self.deps.pool.acquire().await.map_err(sql)?;
        ever_one_tenancy::workspaces::upsert_member(&mut conn, self.workspace, account, role)
            .await?;
        Ok(())
    }

    fn cx(&self, who: &Principal) -> ActionContext {
        ActionContext {
            principal: who.clone(),
            workspace: self.workspace,
        }
    }

    /// Saves `document` as a new workflow, as `who`; answers its id.
    ///
    /// # Errors
    /// The save's refusal (its problems in the message).
    pub async fn save(&self, who: &Principal, document: &Value) -> Result<String, OneError> {
        let document = save::document_of(&serde_json::json!({ "document": document }))?;
        let saved = save::save(
            &self.deps,
            &self.cx(who),
            SaveInput {
                workflow: None,
                document,
                project: None,
                paused: false,
                take_over: false,
            },
        )
        .await?;
        saved["workflow"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| OneError::Internal("a save without an id".into()))
    }

    /// Starts a run by hand; answers `(run, program)`.
    ///
    /// # Errors
    /// The start's refusal.
    pub async fn run(
        &self,
        who: &Principal,
        workflow: &str,
        inputs: &Value,
    ) -> Result<(String, String), OneError> {
        let started = runs::start(&self.deps, &self.cx(who), workflow, inputs).await?;
        Ok((
            started["run"].as_str().unwrap_or_default().to_owned(),
            started["program"].as_str().unwrap_or_default().to_owned(),
        ))
    }

    /// A run of `workflow` started by its first trigger of `kind` with `fields`, through
    /// `runs::start_triggered` as the trigger consumer and `flows.fire` start one: `(run,
    /// program)`.
    ///
    /// # Errors
    /// Forbidden with the reason when the run was refused (`input_target` when a trigger's field
    /// would reach a child's target); a conflict naming what came of it when no run started.
    pub async fn fire(
        &self,
        workflow: &str,
        kind: &str,
        fields: &Value,
    ) -> Result<(String, String), OneError> {
        let kind = self
            .deps
            .triggers
            .get(kind)
            .ok_or_else(|| OneError::not_found(format!("trigger kind `{kind}`")))?;
        let trigger: Option<i32> = sqlx::query_scalar(
            "SELECT idx FROM p_flows.triggers WHERE workflow_id = $1 AND kind = $2 ORDER BY idx LIMIT 1",
        )
        .bind(workflow)
        .bind(kind.spec.id)
        .fetch_optional(&self.deps.pool)
        .await
        .map_err(sql)?;
        let mut tx = self.deps.pool.begin().await.map_err(sql)?;
        let launched = runs::start_triggered(
            &self.deps,
            &mut tx,
            runs::Fire {
                workspace: self.workspace,
                workflow: workflow.to_owned(),
                trigger: trigger.unwrap_or_default(),
                kind: kind.spec.id,
                fields: fields.as_object().cloned().unwrap_or_default(),
                dedupe: ever_one_resources_api::ids::new_id("fix"),
                dedupe_by_place: None,
                bucket: String::new(),
                skip: None,
                refuse: None,
                now: self.deps.starter.now(),
            },
        )
        .await?;
        tx.commit().await.map_err(sql)?;
        match launched {
            runs::Launched::Run { run, program } => Ok((run, program)),
            runs::Launched::Refused { reason, .. } => Err(OneError::forbidden(reason)),
            other => Err(OneError::conflict(format!("{other:?}"))),
        }
    }

    /// The trigger kinds (register a test's own event kind here).
    #[must_use]
    pub fn triggers(&self) -> &FlowTriggers {
        &self.deps.triggers
    }

    /// A run with its step attempts.
    ///
    /// # Errors
    /// Not found.
    pub async fn view(&self, run: &str) -> Result<Value, OneError> {
        runs::get(&self.deps, self.workspace, run).await
    }

    /// The runs of `workflow`, newest first (`flows.runs.list`).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn list(&self, workflow: &str) -> Result<Value, OneError> {
        runs::list(&self.deps, self.workspace, Some(workflow), None, 50).await
    }

    /// A page of up to `limit` runs, of `workflow` or of every workflow, newest first
    /// (`flows.runs.list`).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn list_page(&self, workflow: Option<&str>, limit: i64) -> Result<Value, OneError> {
        runs::list(&self.deps, self.workspace, workflow, None, limit).await
    }

    /// Saves `document` again as a new version of `workflow` held to `who`'s rights, even when
    /// it is unchanged (`take_over`); answers the save's answer.
    ///
    /// # Errors
    /// The save's refusal.
    pub async fn take_over(
        &self,
        who: &Principal,
        workflow: &str,
        document: &Value,
    ) -> Result<Value, OneError> {
        let document = save::document_of(&serde_json::json!({ "document": document }))?;
        let input = SaveInput {
            workflow: Some(workflow.to_owned()),
            document,
            project: None,
            paused: false,
            take_over: true,
        };
        save::save(&self.deps, &self.cx(who), input).await
    }

    /// A run's log lines.
    ///
    /// # Errors
    /// Not found.
    pub async fn logs(&self, run: &str) -> Result<Value, OneError> {
        runs::logs(&self.deps, self.workspace, run, None).await
    }

    /// Cancels a run as `who`.
    ///
    /// # Errors
    /// The cancel's refusal.
    pub async fn cancel(&self, who: &Principal, run: &str) -> Result<Value, OneError> {
        runs::cancel(&self.deps, &self.cx(who), run).await
    }

    /// Answers a waiting approval as `who`.
    ///
    /// # Errors
    /// The approval's refusal.
    pub async fn approve(
        &self,
        who: &Principal,
        run: &str,
        step: &str,
        approved: bool,
    ) -> Result<Value, OneError> {
        runs::approve(&self.deps, &self.cx(who), run, step, approved).await
    }

    /// Replays a run as `who`.
    ///
    /// # Errors
    /// The replay's refusal.
    pub async fn replay(
        &self,
        who: &Principal,
        run: &str,
        from: Option<&str>,
        latest: bool,
    ) -> Result<Value, OneError> {
        runs::replay(&self.deps, &self.cx(who), run, from, latest).await
    }

    /// Saves a new version of `workflow` as `who`.
    ///
    /// # Errors
    /// The save's refusal.
    pub async fn save_version(
        &self,
        who: &Principal,
        workflow: &str,
        document: &Value,
    ) -> Result<Value, OneError> {
        let document = save::document_of(&serde_json::json!({ "document": document }))?;
        save::save(
            &self.deps,
            &self.cx(who),
            SaveInput {
                workflow: Some(workflow.to_owned()),
                document,
                project: None,
                paused: false,
                take_over: false,
            },
        )
        .await
    }

    /// A workflow's state (`active`, `paused`) and pause reason.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn workflow_state(
        &self,
        workflow: &str,
    ) -> Result<(String, Option<String>), OneError> {
        sqlx::query_as("SELECT state, paused_reason FROM p_flows.workflows WHERE id = $1")
            .bind(workflow)
            .fetch_one(&self.deps.pool)
            .await
            .map_err(sql)
    }
}
