//! Opt-in, local-only compute simulator. The action definitions drive all clients.
//! The store below is deliberately separate from real inventory and billing.

pub(crate) mod events;
mod funds;
mod model;
pub(crate) mod placement;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{
    Json, Router,
    routing::{get, post},
};
use ever_one_core::{OneError, Principal};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use serde::Serialize;
use serde_json::{Value, json};

pub(super) use self::model::AgentLimits;
use self::model::{Kind, Order, Simulation};
use crate::{Deps, pg, targets::Http};

#[derive(Clone, Copy, Serialize)]
enum Op {
    Catalog,
    Usage,
    Quote,
    QuoteStatus,
    RequestApproval,
    Approvals,
    DecideApproval,
    List(Kind),
    Get(Kind),
    Commit(Order),
    Stop(Kind),
}

struct Route {
    name: &'static str,
    path: &'static str,
    op: Op,
    description: &'static str,
}

impl Route {
    const fn new(
        name: &'static str,
        path: &'static str,
        op: Op,
        description: &'static str,
    ) -> Self {
        Self {
            name,
            path,
            op,
            description,
        }
    }

    fn method(&self) -> &'static str {
        match self.op {
            Op::List(_)
            | Op::Get(_)
            | Op::Catalog
            | Op::Usage
            | Op::QuoteStatus
            | Op::Approvals => "get",
            _ => "post",
        }
    }

    fn schema(&self) -> Value {
        let id = json!({"type":"string","minLength":1,"maxLength":80});
        let key = json!({"type":"string","minLength":8,"maxLength":80,
            "description":"Use a distinct request key for each intent. Reuse it for retries."});
        let (required, props) = match self.op {
            Op::Catalog | Op::Usage | Op::Approvals | Op::List(_) => (json!([]), json!({})),
            Op::Get(_) | Op::QuoteStatus | Op::RequestApproval => (json!(["id"]), json!({"id":id})),
            Op::DecideApproval => (
                json!(["id", "decision", "maxNanoUsd"]),
                json!({"id":id,"decision":{"type":"string","enum":["approve","reject","withdraw"]},
                  "operationId":{"type":"string","minLength":1,"maxLength":80,
                    "description":"Required only to withdraw an accepted order before placement."},
                  "maxNanoUsd":{"type":"string","minLength":1,"maxLength":20,
                    "description":"The exact simulated quote total reviewed in the console."}}),
            ),
            Op::Stop(_) => (
                json!(["id", "requestKey"]),
                json!({"id":id,"requestKey":key}),
            ),
            Op::Commit(_) => {
                let mut fields = json!({"quoteId":id,"requestKey":key,
                  "maxNanoUsd":{"type":"string","minLength":1,"maxLength":20,
                    "description":"Ceiling in simulated nano-USD, as a decimal integer string."}});
                if self.path.contains("{id}") {
                    fields["id"] = id;
                }
                (json!(["quoteId", "requestKey", "maxNanoUsd"]), fields)
            }
            Op::Quote => (
                json!(["kind", "region", "seconds"]),
                json!({
                    "kind":{"type":"string","enum":["vm","runner","snapshot"]},
                    "region":{"type":"string","enum":["test-1"]},
                    "seconds":{"type":"integer","minimum":1,"maximum":model::MAX_SECONDS,
                        "description":"Maximum duration. CI jobs are limited to 21600 seconds."},
                    "size":{"type":"string","enum":["c4","c8","c16","c32"]},
                    "imageId":{"type":"string","enum":["linux-test"]},
                    "operation":{"type":"string","enum":["start","restore"]},
                    "sourceId":id,
                    "repository":{"type":"string","minLength":3,"maxLength":160},
                    "jobRef":{"type":"string","minLength":1,"maxLength":128},
                    "gib":{"type":"integer","minimum":1,"maximum":4096}
                }),
            ),
        };
        json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
    }
}

const ROUTES: &[Route] = &[
    Route::new(
        "compute.rentals.catalog",
        "/rentals/catalog",
        Op::Catalog,
        "Check whether the compute simulator is enabled and list its test rates.",
    ),
    Route::new(
        "compute.rentals.usage",
        "/rentals/usage",
        Op::Usage,
        "Inspect simulated team usage, remaining test credit and the history of every interval.",
    ),
    Route::new(
        "compute.rentals.quote",
        "/rentals/quote",
        Op::Quote,
        "Estimate a simulation. VMs require size and imageId, or size, operation and sourceId. Runners require size, repository and jobRef. Snapshots require sourceId and gib. No charges.",
    ),
    Route::new(
        "compute.rentals.quote_status",
        "/rentals/quotes/{id}",
        Op::QuoteStatus,
        "Read your own unused simulated quote and its approval status before accepting.",
    ),
    Route::new(
        "compute.rentals.request_approval",
        "/rentals/quotes/{id}/request",
        Op::RequestApproval,
        "Request a signed-in manager's approval of this exact automated simulation quote. Does not extend its deadline.",
    ),
    Route::new(
        "compute.rentals.approvals",
        "/rentals/approvals",
        Op::Approvals,
        "Signed-in managers can review pending and approved simulated orders in the console. API keys cannot review orders.",
    ),
    Route::new(
        "compute.rentals.decide_approval",
        "/rentals/quotes/{id}/decide",
        Op::DecideApproval,
        "A signed-in manager can approve or reject an agent quote, or withdraw a queued order before placement. Never delegate this decision.",
    ),
    Route::new(
        "compute.rentals.list",
        "/rentals",
        Op::List(Kind::Vm),
        "List simulated VMs.",
    ),
    Route::new(
        "compute.rentals.get",
        "/rentals/{id}",
        Op::Get(Kind::Vm),
        "Inspect a simulated VM.",
    ),
    Route::new(
        "compute.rentals.create",
        "/rentals",
        Op::Commit(Order::Create),
        "Accept a simulated VM quote. No host is allocated or billed.",
    ),
    Route::new(
        "compute.rentals.start",
        "/rentals/{id}/start",
        Op::Commit(Order::Start),
        "Accept a restart quote for a simulated VM.",
    ),
    Route::new(
        "compute.rentals.stop",
        "/rentals/{id}/stop",
        Op::Stop(Kind::Vm),
        "Stop a simulated VM interval.",
    ),
    Route::new(
        "compute.runners.list",
        "/runners",
        Op::List(Kind::Runner),
        "List simulated CI jobs.",
    ),
    Route::new(
        "compute.runners.get",
        "/runners/{id}",
        Op::Get(Kind::Runner),
        "Inspect a simulated CI job.",
    ),
    Route::new(
        "compute.runners.create",
        "/runners",
        Op::Commit(Order::Runner),
        "Accept a simulated runner quote. No workflow runs or incurs charges.",
    ),
    Route::new(
        "compute.runners.cancel",
        "/runners/{id}/cancel",
        Op::Stop(Kind::Runner),
        "Cancel a simulated CI job.",
    ),
    Route::new(
        "compute.snapshots.list",
        "/snapshots",
        Op::List(Kind::Snapshot),
        "List simulated snapshots.",
    ),
    Route::new(
        "compute.snapshots.get",
        "/snapshots/{id}",
        Op::Get(Kind::Snapshot),
        "Inspect a simulated snapshot.",
    ),
    Route::new(
        "compute.snapshots.create",
        "/snapshots",
        Op::Commit(Order::Snapshot),
        "Accept a simulated snapshot quote. No data is copied or billed.",
    ),
    Route::new(
        "compute.snapshots.restore",
        "/snapshots/{id}/restore",
        Op::Commit(Order::Restore),
        "Accept a simulated restore quote for a new simulated VM.",
    ),
];

pub(super) fn routes() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    ROUTES.iter().map(|r| (r.method(), r.path, r.name))
}

struct SimulationAction {
    route: &'static Route,
    deps: Option<Deps>,
}

impl SimulationAction {
    fn limits(&self) -> Option<AgentLimits> {
        self.deps.as_ref()?.settings.rental_agent_limits
    }

    fn review_required(&self) -> bool {
        self.limits().is_some()
            || self
                .deps
                .as_ref()
                .is_some_and(|d| d.settings.rental_agent_approval)
    }

    fn protected(&self) -> bool {
        self.limits().is_some()
            && matches!(
                self.route.op,
                Op::Commit(_) | Op::RequestApproval | Op::DecideApproval
            )
    }
}

#[async_trait]
impl Action for SimulationAction {
    fn name(&self) -> &'static str {
        self.route.name
    }
    fn description(&self) -> &'static str {
        self.route.description
    }
    fn input_schema(&self) -> Value {
        self.route.schema()
    }
    fn permission(&self) -> &'static str {
        if self.protected() {
            "compute:spend"
        } else if self.destructive() || matches!(self.route.op, Op::Approvals) {
            "compute:manage"
        } else {
            "compute:read"
        }
    }
    fn additional_permissions(&self) -> &'static [&'static str] {
        if self.protected() {
            &["compute:manage"]
        } else {
            &[]
        }
    }
    fn explicit_key_scopes(&self) -> bool {
        self.protected()
    }
    fn allows_principal(&self, principal: &Principal) -> bool {
        let session = matches!(
            principal,
            Principal::Account { .. } | Principal::WorkspaceSession { .. }
        );
        match self.route.op {
            Op::Approvals | Op::DecideApproval => session,
            Op::Commit(_) | Op::RequestApproval if self.limits().is_some() => {
                session || matches!(principal, Principal::ApiKey { .. })
            }
            _ => true,
        }
    }
    fn destructive(&self) -> bool {
        matches!(
            self.route.op,
            Op::Commit(_) | Op::Stop(_) | Op::RequestApproval | Op::DecideApproval
        )
    }
    fn read_only(&self) -> bool {
        // Even a non-binding estimate stores a quote in a limited journal slot.
        self.route.method() == "get"
    }
    fn allows_mcp(&self, principal: &Principal) -> bool {
        // A cookie-authenticated tool must never act as its own human reviewer.
        match self.route.op {
            Op::Approvals | Op::DecideApproval => false,
            Op::Quote | Op::RequestApproval | Op::QuoteStatus | Op::Commit(_)
                if self.review_required() =>
            {
                matches!(principal, Principal::ApiKey { .. })
            }
            _ => true,
        }
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = self
            .deps
            .as_ref()
            .ok_or_else(|| OneError::NotConfigured("compute is not started".into()))?;
        if matches!(self.route.op, Op::Catalog) {
            let mut catalog = model::catalog(deps.settings.rental_simulation);
            if deps.settings.rental_simulation {
                if deps.settings.rental_queued_delivery {
                    model::queue::describe(&mut catalog);
                }
                catalog["agentApprovalRequired"] = json!(self.review_required());
                if let Some(limits) = self.limits() {
                    catalog["agentLimits"] = limits.view();
                }
            }
            return Ok(catalog);
        }
        if !deps.settings.rental_simulation {
            return Err(OneError::NotConfigured(
                "compute simulation is disabled".into(),
            ));
        }
        if !self.allows_principal(&cx.principal) {
            return Err(OneError::forbidden("unsupported simulation principal"));
        }
        execute(deps, cx, self.route, input).await
    }
}

pub(super) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    ROUTES
        .iter()
        .filter(|r| {
            matches!(r.op, Op::Catalog) || deps.is_none_or(|d| d.settings.rental_simulation)
        })
        .map(|route| {
            Arc::new(SimulationAction {
                route,
                deps: deps.cloned(),
            }) as Arc<dyn Action>
        })
        .collect()
}

fn caller(principal: &Principal) -> Result<String, OneError> {
    let account = principal
        .account()
        .ok_or_else(|| OneError::forbidden("a user is required"))?;
    Ok(match principal {
        Principal::ApiKey { key, .. } => format!("key:{account}:{key}"),
        Principal::Assistant { .. } => format!("assistant:{account}"),
        Principal::Workflow { workflow, run, .. } => format!("workflow:{account}:{workflow}:{run}"),
        Principal::Account { .. } | Principal::WorkspaceSession { .. } => format!("user:{account}"),
        _ => return Err(OneError::forbidden("unsupported principal")),
    })
}

// Serialize writers on the team's row. This is intentionally a bounded simulation journal,
// not the ledger: no record can ever become a real purchase. There are no external calls.
async fn execute(
    deps: &Deps,
    cx: &ActionContext,
    route: &Route,
    input: Value,
) -> Result<Value, OneError> {
    let identity = caller(&cx.principal)?;
    let workspace = cx.workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let select = if route.method() == "post" {
        sqlx::query(
            "INSERT INTO p_compute.rental_simulations (workspace_id)
                     VALUES ($1) ON CONFLICT (workspace_id) DO NOTHING",
        )
        .bind(&workspace)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        "SELECT journal FROM p_compute.rental_simulations WHERE workspace_id=$1 FOR UPDATE"
    } else {
        "SELECT journal FROM p_compute.rental_simulations WHERE workspace_id=$1"
    };
    let journal: Option<Value> = sqlx::query_scalar(select)
        .bind(&workspace)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
    let mut state: Simulation = journal
        .map(serde_json::from_value)
        .transpose()
        .map_err(OneError::internal)?
        .unwrap_or_default();
    state.agent_approval = deps.settings.rental_agent_approval;
    state.queued_delivery = deps.settings.rental_queued_delivery;
    state.agent_limits = deps.settings.rental_agent_limits;
    if matches!(route.op, Op::Approvals)
        || (matches!(route.op, Op::DecideApproval) && input["decision"] == "withdraw")
    {
        // Placement acquires the same workspace lock before writing its
        // receipt. A stale list alone can never authorize a withdrawal.
        state.assigned = sqlx::query_scalar::<_, String>(
            "SELECT operation_id FROM p_compute.rental_placements WHERE workspace_id=$1",
        )
        .bind(&workspace)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?
        .into_iter()
        .collect();
    }
    // The order may have queued behind another writer. Recheck the key after
    // acquiring the journal lock, even on a replay. Stop and cancel stay usable.
    if state.agent_limits.is_some()
        && matches!(route.op, Op::Commit(_) | Op::RequestApproval)
        && matches!(cx.principal, Principal::ApiKey { .. })
    {
        deps.tenancy
            .recheck_key_scopes(
                &deps.pool,
                &mut tx,
                &cx.principal,
                cx.workspace,
                &["compute:spend", "compute:manage"],
            )
            .await?;
    }
    let now = events::clock(&mut tx).await?;
    // A worker can have persisted delivery without acknowledging it yet.
    // Under the same lock, first account for any time already delivered.
    if let Op::Stop(kind) = route.op
        && let Some(id) = input["id"].as_str()
        && let Some(operation) = state.waiting_resource(kind, id)
    {
        placement::reconcile(&mut tx, &workspace, &mut state, &operation, now).await?;
    }
    let result = state.execute(&identity, route.op, input, now)?;
    if result.changed {
        events::record(
            &mut tx,
            &workspace,
            &mut state,
            route.op,
            &result.response,
            &cx.principal,
            now,
        )
        .await?;
        events::save(&mut tx, &workspace, &state).await?;
        audit_change(&mut tx, cx, route, &result.response).await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(result.response)
}

async fn audit_change(
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    route: &Route,
    response: &Value,
) -> Result<(), OneError> {
    let (kind, id, data) = if matches!(route.op, Op::RequestApproval | Op::DecideApproval) {
        let id = response["quoteId"]
            .as_str()
            .ok_or_else(|| OneError::internal("missing simulation quote"))?;
        let mut data = json!({"action":route.name,"approval":response["approval"],
                              "totalNanoUsd":response["totalNanoUsd"]});
        if response["approval"] == "withdrawn" {
            data["operationId"] = response["operationId"].clone();
            data["releasedNanoUsd"] = response["releasedNanoUsd"].clone();
        }
        ("compute.rental_approval", id, data)
    } else if let Some(id) = response["id"].as_str() {
        (
            "compute.rental_simulated",
            id,
            json!({"action":route.name,"operationId":response["operationId"]}),
        )
    } else {
        return Ok(());
    };
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&cx.principal, kind)
            .in_workspace(cx.workspace)
            .target(format!("simulation:{id}"))
            .data(data),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

fn bind_path(mut body: Value, params: &BTreeMap<String, String>) -> ApiResult<Value> {
    if let Some(id) = params.get("id") {
        let map = body
            .as_object_mut()
            .ok_or_else(|| ApiError::invalid("expected an object"))?;
        if map.insert("id".into(), json!(id)).is_some() {
            return Err(ApiError::invalid("supply the id only in the path"));
        }
    }
    Ok(body)
}

/// REST and MCP both enter through the same action and permission check.
pub(super) fn router(http: Http) -> Router {
    let mut router = Router::new();
    for (method, path, name) in routes() {
        let handler = if method == "get" {
            get(
                move |State(h): State<Http>,
                      CurrentPrincipal(p): CurrentPrincipal,
                      Path(params): Path<BTreeMap<String, String>>| async move {
                    h.run(&p, name, bind_path(json!({}), &params)?)
                        .await
                        .map(Json)
                },
            )
        } else {
            post(
                move |State(h): State<Http>,
                      CurrentPrincipal(p): CurrentPrincipal,
                      Path(params): Path<BTreeMap<String, String>>,
                      Json(body): Json<Value>| async move {
                    h.run(&p, name, bind_path(body, &params)?).await.map(Json)
                },
            )
        };
        router = router.route(path, handler);
    }
    router.with_state(http)
}
