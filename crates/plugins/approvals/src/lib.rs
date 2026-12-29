//! `approvals` — protected environments (spec 044 / H23 decisions 18 and 19).
//!
//! One rule per environment: how many distinct approvals a deployment there needs and from whom,
//! a wait after the last one, how recent an approver's sign-in must be, freezes that refuse every
//! trigger, a timeout, what it applies to, and whether a rollback needs approval. The plugin is
//! the provider of H10's `DeployApprovals` slot; the decisions on a deployment are H10's rows.
//! Without a rule (or without this plugin), nothing needs approval: today's behaviour.
//!
//! - `GET /v1/approvals/rules/{environment}` (`approvals:read` on the environment)
//! - `PUT /v1/approvals/rules/{environment}` (`approvals:manage` there), audited
//! - `DELETE /v1/approvals/rules/{environment}` (`approvals:manage` there), audited
//! - `GET /v1/approvals/requests[?state=]` (the requests on environments the caller may read)
//! - `GET /v1/approvals/requests/{id}` (`approvals:read` on its environment)
//! - `POST /v1/approvals/requests/{id}:approve|:reject` (`{ comment }`), audited
//! - `POST /v1/approvals/requests/{id}:cancel` (whoever asked, or `approvals:manage` there) and
//!   `:override` (`{ reason }`, `approvals:manage` there: decision 21), audited
//! - `POST /v1/approvals/rules/{environment}:override` (`{ reason, minutes }`): the freezes refuse
//!   nothing for that long (decision 21), audited
//!
//! It also provides `ActionApprovals` (decision 20): what is not a deployment (rollout waves,
//! bulk deletes, restores, environment and resource deletes) asks it, and people decide on the
//! requests it opens ([`requests`]). Events `approval.requested|approved|rejected|expired|voided`
//! go on `approvals:<workspace>`.
//!
//! Its tokens are hosting tokens: a role binding grants them on a project or environment.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod actions;
mod inbox;
pub mod overrides;
mod records;
pub mod requests;
pub mod rules;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::{AccessScope, Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_deploy_api::approvals::ActionApprovals;
use ever_one_deploy_api::pipeline::{
    ApprovalPolicy, ApprovalQuery, ApprovalRequirement, DeciderQuery, DeployApprovals,
};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::{
    Capability, CoreAccess, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_resources_api::slots::{ResourceCatalog, ScopeOf};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

pub use rules::Rule;

/// Reading an environment's rule.
pub const READ: &str = "approvals:read";

/// Changing it.
pub const MANAGE: &str = "approvals:manage";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("approvals"),
    name: "Approvals",
    version: "0.1.0",
    description: "Protected environments: approval rules, freezes, and the deploy approvals policy.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[READ, MANAGE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_114_180_000,
        name: "rules",
        sql: include_str!("../migrations/20261114180000_rules.sql"),
    },
    Migration {
        version: 20_261_115_090_000,
        name: "requests",
        sql: include_str!("../migrations/20261115090000_requests.sql"),
    },
    Migration {
        version: 20_261_115_150_000,
        name: "overrides",
        sql: include_str!("../migrations/20261115150000_overrides.sql"),
    },
    Migration {
        version: 20_261_229_041_000,
        name: "questions",
        sql: include_str!("../migrations/20261229041000_questions.sql"),
    },
];

/// The request states a listing may ask for.
const STATES: [&str; 7] = [
    "pending", "approved", "rejected", "expired", "void", "used", "canceled",
];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    catalog: ResourceCatalog,
    records: records::Records,
    /// Durable programs to wake on a decision; `None` in a build that runs none.
    programs: Option<ever_one_programs::Starter>,
}

/// The plugin.
#[derive(Default)]
pub struct ApprovalsPlugin {
    deps: OnceLock<Deps>,
}

impl std::fmt::Debug for ApprovalsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalsPlugin").finish_non_exhaustive()
    }
}

impl ApprovalsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// The `DeployApprovals` provider: the environment's rule, read at the moment of asking, and who
/// may decide on a deployment that waits on it.
struct Policy {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
}

#[async_trait]
impl ApprovalPolicy for Policy {
    async fn requirement(&self, query: &ApprovalQuery) -> Result<ApprovalRequirement, OneError> {
        let mut conn = self.pool.acquire().await.map_err(|e| OneError::Upstream {
            service: "postgres".into(),
            message: e.to_string(),
        })?;
        let now = OffsetDateTime::now_utc();
        Ok(
            match overrides::rule_in_force(&mut conn, query.workspace, &query.environment, now)
                .await?
            {
                Some(rule) => rules::requirement(&rule, query.trigger, now),
                None => ApprovalRequirement::none(),
            },
        )
    }

    /// Decision 18 for a deployment: as for an action request, against what
    /// the deployment stored when it began waiting; whether they asked for it is H10's check.
    async fn refusal(&self, query: &DeciderQuery) -> Result<Option<String>, OneError> {
        let person = matches!(
            query.principal,
            Principal::Account { .. }
                | Principal::WorkspaceSession { .. }
                | Principal::ApiKey { .. }
        );
        let Some(account) = query.principal.account().filter(|_| person) else {
            return Ok(Some(
                "a person decides, not an assistant or the platform".into(),
            ));
        };
        let approver = self
            .tenancy
            .approver(query.workspace, account, query.principal.session())
            .await?;
        let named: Vec<rules::Subject> = query
            .eligible
            .get("subjects")
            .and_then(|s| serde_json::from_value(s.clone()).ok())
            .unwrap_or_default();
        let who = requests::Decider {
            account: account.to_string(),
            holds_approve: query.holds_approve,
            approver: &approver,
            by_key: matches!(query.principal, Principal::ApiKey { .. }),
        };
        Ok(requests::who_may_not(
            None,
            &named,
            query.recent_auth_minutes.map(i64::from),
            &who,
            OffsetDateTime::now_utc(),
        ))
    }
}

#[async_trait]
impl Plugin for ApprovalsPlugin {
    fn actions(&self) -> Vec<Arc<dyn ever_one_plugin_api::Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_approvals",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        // No pages yet: the Protection page comes with the console.
        Ok(Vec::new())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        let programs = r.get::<ever_one_programs::Starter>();
        let tenancy = r.require::<TenancyAuthorizer>(MANIFEST.id)?;
        if let Some(slot) = r.get::<DeployApprovals>() {
            slot.install(Arc::new(Policy {
                pool: pool.clone(),
                tenancy: tenancy.clone(),
            }))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(slot) = r.get::<ActionApprovals>() {
            slot.install(Arc::new(requests::Policy {
                pool: pool.clone(),
                programs: programs.clone(),
            }))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let records = records::Records {
            pool: pool.clone(),
            kinds: r
                .get::<ever_one_approvals_api::ApprovalKinds>()
                .unwrap_or_default(),
            programs: programs.clone(),
        };
        if let Some(slot) = r.get::<ever_one_approvals_api::ApprovalRecords>() {
            slot.install(Arc::new(records.clone()))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(Deps {
            records,
            pool,
            tenancy,
            catalog: r.get::<ResourceCatalog>().unwrap_or_default(),
            programs,
        });
        Ok(())
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        // Waking the programs that wait on a request.
        &[CoreAccess::Programs]
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![Arc::new(Sweep {
                    pool: d.pool.clone(),
                    records: d.records.clone(),
                    programs: d.programs.clone(),
                }) as Arc<dyn JobHandler>]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: requests::SWEEP_JOB,
            every: std::time::Duration::from_mins(5),
            payload: json!({}),
        }]
    }
}

impl HttpSurface for ApprovalsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route(
                "/rules/{environment}",
                get(get_rule)
                    .put(put_rule)
                    .delete(delete_rule)
                    .post(rule_op),
            )
            .route("/inbox", get(inbox::list))
            .route("/inbox/{id}", get(inbox::get).post(inbox::answer))
            .route("/requests", get(list_requests))
            .route("/requests/{id}", get(get_request).post(request_op))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "approvals:",
            access: TopicAccess::Workspace { permission: READ },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("approvals.asked", records::EVENT_FIELDS),
            ("approvals.answered", records::EVENT_FIELDS),
            ("approvals.ended", records::EVENT_FIELDS),
            ("approval.requested", requests::EVENT_FIELDS),
            ("approval.approved", requests::EVENT_FIELDS),
            ("approval.rejected", requests::EVENT_FIELDS),
            ("approval.expired", requests::EVENT_FIELDS),
            ("approval.voided", requests::EVENT_FIELDS),
            ("approval.overridden", requests::EVENT_FIELDS),
            ("approval.canceled", requests::EVENT_FIELDS),
        ]
    }
}

/// [`requests::sweep`] as a job.
struct Sweep {
    records: records::Records,
    pool: PgPool,
    programs: Option<ever_one_programs::Starter>,
}

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        requests::SWEEP_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        if let Err(error) = self.records.expire(&self.pool).await {
            return JobOutcome::Retry(error.to_string());
        }
        match requests::sweep(&self.pool, self.programs.as_ref()).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

/// An environment's scope in `workspace`, or not found.
async fn environment_scope(
    catalog: ResourceCatalog,
    workspace: WorkspaceId,
    environment: String,
) -> Result<AccessScope, OneError> {
    catalog
        .access_scope(workspace, ScopeOf::Environment(&environment))
        .await?
        .ok_or_else(|| OneError::not_found("environment"))
}

/// Checks `permission` on the environment; its access and scope.
async fn require(
    deps: &Deps,
    principal: &ever_one_core::Principal,
    permission: &str,
    environment: &str,
) -> ApiResult<(Access, AccessScope)> {
    let catalog = deps.catalog.clone();
    let env = environment.to_owned();
    let access = Access::require_on(&deps.pool, &deps.tenancy, principal, permission, |ws| {
        environment_scope(catalog, ws, env)
    })
    .await?;
    // Read again for the audit row: the check above already proved it exists.
    let scope = environment_scope(
        deps.catalog.clone(),
        access.workspace,
        environment.to_owned(),
    )
    .await?;
    Ok((access, scope))
}

fn pg(e: sqlx::Error) -> ApiError {
    ApiError::from(OneError::from(ever_one_db::DbError::sql(e)))
}

async fn get_rule(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(environment): Path<String>,
) -> ApiResult<Json<rules::Stored>> {
    get_rule_in(&deps, &principal, &environment).await.map(Json)
}

/// An environment's rule (`approvals.rules.get`).
pub(crate) async fn get_rule_in(
    deps: &Deps,
    principal: &Principal,
    environment: &str,
) -> ApiResult<rules::Stored> {
    let (access, _) = require(deps, principal, READ, environment).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    rules::get(&mut conn, access.workspace, environment)
        .await?
        .ok_or_else(|| ApiError::not_found("approval rule"))
}

async fn put_rule(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(environment): Path<String>,
    Json(rule): Json<Rule>,
) -> ApiResult<Json<rules::Stored>> {
    put_rule_in(&deps, &principal, &environment, rule)
        .await
        .map(Json)
}

/// Writes an environment's rule (`approvals.rules.put`).
pub(crate) async fn put_rule_in(
    deps: &Deps,
    principal: &Principal,
    environment: &str,
    rule: Rule,
) -> ApiResult<rules::Stored> {
    let (access, scope) = require(deps, principal, MANAGE, environment).await?;
    rule.check().map_err(ApiError::invalid)?;
    let project = scope
        .project
        .clone()
        .ok_or_else(|| ApiError::not_found("environment"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    rules::put(
        &mut tx,
        access.workspace,
        environment,
        &project,
        &rule,
        &access.account.to_string(),
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approvals.rule_changed")
            .in_workspace(access.workspace)
            .target(format!("environment:{environment}"))
            .scoped(scope)
            .data(json!({ "rule": rule })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    let stored = rules::get(&mut tx, access.workspace, environment)
        .await?
        .ok_or_else(ApiError::internal)?;
    tx.commit().await.map_err(pg)?;
    Ok(stored)
}

async fn delete_rule(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(environment): Path<String>,
) -> ApiResult<StatusCode> {
    delete_rule_in(&deps, &principal, &environment).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes an environment's rule (`approvals.rules.delete`).
pub(crate) async fn delete_rule_in(
    deps: &Deps,
    principal: &Principal,
    environment: &str,
) -> ApiResult<()> {
    let (access, scope) = require(deps, principal, MANAGE, environment).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !rules::delete(&mut tx, access.workspace, environment).await? {
        return Err(ApiError::not_found("approval rule"));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approvals.rule_deleted")
            .in_workspace(access.workspace)
            .target(format!("environment:{environment}"))
            .scoped(scope),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── action approval requests (decision 20) ──────────────────────────────────

/// The scope of request `id`'s environment in `workspace`, or not found.
async fn request_scope(
    deps: Deps,
    workspace: WorkspaceId,
    id: String,
) -> Result<AccessScope, OneError> {
    let environment = {
        let mut conn = deps
            .pool
            .acquire()
            .await
            .map_err(|e| OneError::from(ever_one_db::DbError::sql(e)))?;
        requests::get(&mut conn, workspace, &id, false)
            .await?
            .ok_or_else(|| OneError::not_found("approval request"))?
            .environment_id
    };
    environment_scope(deps.catalog, workspace, environment).await
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    #[serde(default)]
    state: Option<String>,
}

async fn list_requests(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<requests::Request>>> {
    list_requests_in(&deps, &principal, query.state.as_deref())
        .await
        .map(Json)
}

/// The requests on environments the caller may read (`approvals.requests.list`).
pub(crate) async fn list_requests_in(
    deps: &Deps,
    principal: &Principal,
    state: Option<&str>,
) -> ApiResult<Vec<requests::Request>> {
    if let Some(state) = state
        && !STATES.contains(&state)
    {
        return Err(ApiError::invalid(format!(
            "state is one of {}",
            STATES.join(", ")
        )));
    }
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, principal, READ).await?;
    let filter = deps
        .tenancy
        .visible(principal, access.workspace, READ)
        .await?;
    let rows = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        requests::list(&mut conn, access.workspace, state, 200).await?
    };
    // The requests on environments the caller may read, each environment's scope read once.
    let mut scopes: std::collections::BTreeMap<String, bool> = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for r in rows {
        let reached = if let Some(reached) = scopes.get(&r.environment_id) {
            *reached
        } else {
            let reached = deps
                .catalog
                .access_scope(access.workspace, ScopeOf::Environment(&r.environment_id))
                .await?
                .is_some_and(|scope| filter.matches(&scope));
            scopes.insert(r.environment_id.clone(), reached);
            reached
        };
        if reached {
            out.push(r);
        }
    }
    Ok(out)
}

async fn get_request(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<requests::Request>> {
    get_request_in(&deps, &principal, &id).await.map(Json)
}

/// One request (`approvals.requests.get`).
pub(crate) async fn get_request_in(
    deps: &Deps,
    principal: &Principal,
    id: &str,
) -> ApiResult<requests::Request> {
    let (d, rid) = (deps.clone(), id.to_owned());
    let access = Access::require_on(&deps.pool, &deps.tenancy, principal, READ, move |ws| {
        request_scope(d, ws, rid)
    })
    .await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    requests::get(&mut conn, access.workspace, id, false)
        .await?
        .ok_or_else(|| ApiError::not_found("approval request"))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    #[serde(default)]
    comment: Option<String>,
    /// An override's reason (decision 21).
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /requests/{id}:approve`, `:reject`, `:cancel` and `:override` (decision 27's REST
/// shape).
async fn request_op(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<DecisionBody>>,
) -> ApiResult<Json<requests::Request>> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    match id.rsplit_once(':') {
        Some((id, "approve")) => decide(&deps, &principal, id, true, body.comment.as_deref()).await,
        Some((id, "reject")) => decide(&deps, &principal, id, false, body.comment.as_deref()).await,
        Some((id, "cancel")) => cancel_request(&deps, &principal, id).await,
        Some((id, "override")) => {
            override_request(
                &deps,
                &principal,
                id,
                body.reason.as_deref().unwrap_or_default(),
            )
            .await
        }
        _ => Err(ApiError::not_found(
            "no such operation on an approval request",
        )),
    }
}

/// Who overrides is a person, never a service account, an assistant or the platform (decision 21).
async fn person(deps: &Deps, principal: &Principal, access: &Access) -> ApiResult<()> {
    if !matches!(
        principal,
        Principal::Account { .. } | Principal::WorkspaceSession { .. } | Principal::ApiKey { .. }
    ) {
        return Err(ApiError::from(OneError::Forbidden(
            "a person overrides, not an assistant or the platform".into(),
        )));
    }
    let approver = deps
        .tenancy
        .approver(access.workspace, access.account, principal.session())
        .await?;
    if !approver.person {
        return Err(ApiError::from(OneError::Forbidden(
            "service-account: a service account never overrides".into(),
        )));
    }
    Ok(())
}

/// Cancels a request: whoever asked for it, or a holder of `approvals:manage` on its environment.
pub(crate) async fn cancel_request(
    deps: &Deps,
    principal: &Principal,
    id: &str,
) -> ApiResult<Json<requests::Request>> {
    let (d, rid) = (deps.clone(), id.to_owned());
    let access = Access::require_on(&deps.pool, &deps.tenancy, principal, READ, move |ws| {
        request_scope(d, ws, rid)
    })
    .await?;
    let scope = request_scope(deps.clone(), access.workspace, id.to_owned()).await?;
    let may_manage = deps
        .tenancy
        .authorize_scoped(principal, access.workspace, MANAGE, &scope)
        .await
        .is_ok();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let canceled = requests::cancel(
        &mut tx,
        deps.programs.as_ref(),
        access.workspace,
        id,
        &access.account.to_string(),
        may_manage,
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approval.canceled")
            .in_workspace(access.workspace)
            .target(format!("approval:{id}"))
            .scoped(scope)
            .data(json!({ "action": canceled.action, "subject": canceled.subject })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(canceled))
}

/// Overrides the approvals a request waits for (decision 21): `approvals:manage` on its
/// environment, a person, a typed reason of 20 characters or more.
pub(crate) async fn override_request(
    deps: &Deps,
    principal: &Principal,
    id: &str,
    reason: &str,
) -> ApiResult<Json<requests::Request>> {
    let reason = requests::override_reason(reason)?;
    let (d, rid) = (deps.clone(), id.to_owned());
    let access = Access::require_on(&deps.pool, &deps.tenancy, principal, MANAGE, move |ws| {
        request_scope(d, ws, rid)
    })
    .await?;
    person(deps, principal, &access).await?;
    let scope = request_scope(deps.clone(), access.workspace, id.to_owned()).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let overridden = requests::override_request(
        &mut tx,
        deps.programs.as_ref(),
        access.workspace,
        id,
        &access.account.to_string(),
        reason,
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approval.overridden")
            .in_workspace(access.workspace)
            .target(format!("approval:{id}"))
            .scoped(scope)
            .data(json!({
                "reason": reason,
                "action": overridden.action,
                "subject": overridden.subject,
            })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(overridden))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OverrideBody {
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) minutes: Option<u32>,
}

/// `POST /rules/{environment}:override` (decision 21): for `minutes` (60 by default, a day at
/// most) the environment's freezes refuse nothing; its approvals are still asked for. Only while
/// a freeze is in force or begins within that time.
async fn rule_op(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(environment): Path<String>,
    Json(body): Json<OverrideBody>,
) -> ApiResult<(StatusCode, Json<overrides::Override>)> {
    let Some((environment, "override")) = environment.rsplit_once(':') else {
        return Err(ApiError::not_found("no such operation on an approval rule"));
    };
    let created = override_freezes_in(&deps, &principal, environment, &body).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Lifts an environment's freezes for a while (`approvals.rules.override`, decision 21).
pub(crate) async fn override_freezes_in(
    deps: &Deps,
    principal: &Principal,
    environment: &str,
    body: &OverrideBody,
) -> ApiResult<overrides::Override> {
    let reason = requests::override_reason(&body.reason)?;
    let minutes = overrides::minutes(body.minutes)?;
    let (access, scope) = require(deps, principal, MANAGE, environment).await?;
    person(deps, principal, &access).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let now = OffsetDateTime::now_utc();
    let until = now + time::Duration::minutes(i64::from(minutes));
    let frozen = rules::get(&mut tx, access.workspace, environment)
        .await?
        .is_some_and(|s| s.rule.freeze.iter().any(|f| f.from < until && now < f.to));
    if !frozen {
        return Err(ApiError::from(OneError::conflict(
            "not-frozen: no freeze of this environment holds within that time",
        )));
    }
    let created = overrides::create(
        &mut tx,
        access.workspace,
        environment,
        reason,
        &access.account.to_string(),
        minutes,
    )
    .await?;
    overrides::announce(&mut tx, access.workspace, &created).await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approval.overridden")
            .in_workspace(access.workspace)
            .target(format!("environment:{environment}"))
            .scoped(scope)
            .data(json!({ "freeze": true, "override": created })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(created)
}

/// A person's decision on a request: they read its environment, then the request decides
/// whether they may decide (a person, not its requester, one of the rule's approvers or a holder
/// of `deployments:approve` there, signed in recently enough).
pub(crate) async fn decide(
    deps: &Deps,
    principal: &Principal,
    id: &str,
    approve: bool,
    comment: Option<&str>,
) -> ApiResult<Json<requests::Request>> {
    let (d, rid) = (deps.clone(), id.to_owned());
    let access = Access::require_on(&deps.pool, &deps.tenancy, principal, READ, move |ws| {
        request_scope(d, ws, rid)
    })
    .await?;
    if !matches!(
        principal,
        Principal::Account { .. } | Principal::WorkspaceSession { .. } | Principal::ApiKey { .. }
    ) {
        return Err(ApiError::from(OneError::Forbidden(
            "a person decides, not an assistant or the platform".into(),
        )));
    }
    let scope = request_scope(deps.clone(), access.workspace, id.to_owned()).await?;
    let holds_approve = deps
        .tenancy
        .authorize_scoped(principal, access.workspace, "deployments:approve", &scope)
        .await
        .is_ok();
    let approver = deps
        .tenancy
        .approver(access.workspace, access.account, principal.session())
        .await?;
    let who = requests::Decider {
        account: access.account.to_string(),
        holds_approve,
        approver: &approver,
        by_key: matches!(principal, Principal::ApiKey { .. }),
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let decided = requests::decide(
        &mut tx,
        deps.programs.as_ref(),
        access.workspace,
        id,
        &who,
        approve,
        comment,
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(
            &access.principal,
            if approve {
                "approval.approved"
            } else {
                "approval.rejected"
            },
        )
        .in_workspace(access.workspace)
        .target(format!("approval:{id}"))
        .scoped(scope)
        .data(json!({
            "comment": comment,
            "action": decided.action,
            "subject": decided.subject,
            "state": decided.state,
        })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(decided))
}
