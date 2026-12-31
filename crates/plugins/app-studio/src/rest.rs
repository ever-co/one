//! The local handoff over the authenticated workspace API.
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use ever_one_http_api::{ApiResult, CurrentPrincipal, HttpSurface};
use ever_one_plugin_api::{ActionContext, PluginId};
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AppStudioPlugin, Deps, MANIFEST, actions::Op};

impl HttpSurface for AppStudioPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/settings", get(settings))
            .route("/rights", post(rights))
            .route("/rights/seen", post(seen))
            .route("/templates", get(templates))
            .route("/templates/{template}", get(template))
            .route("/prompts/{name}", get(prompt))
            .route("/sessions", get(list).post(create))
            .route("/sessions/{id}", get(session))
            .route("/sessions/{id}/cancel", post(cancel))
            .with_state(deps)
    }
}

type Response = ApiResult<Json<Value>>;

async fn rights(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Json(input): Json<Value>,
) -> Response {
    call(deps, p, Op::Rights, input).await
}

// Never register a receipt as a tool. Only a fresh browser session can write it.
async fn seen(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Json(input): Json<crate::rights::Read>,
) -> Response {
    let a = Access::require(&deps.pool, &deps.tenancy, &principal, crate::READ).await?;
    let cx = ActionContext {
        workspace: a.workspace,
        principal,
    };
    Ok(Json(crate::rights::seen(&deps, &cx, input).await?))
}

async fn call(
    deps: Deps,
    CurrentPrincipal(principal): CurrentPrincipal,
    op: Op,
    input: Value,
) -> Response {
    let access = Access::require(&deps.pool, &deps.tenancy, &principal, op.permission()).await?;
    let cx = ActionContext {
        workspace: access.workspace,
        principal,
    };
    Ok(Json(op.execute(&deps, &cx, input).await?))
}

async fn settings(State(deps): State<Deps>, p: CurrentPrincipal) -> Response {
    call(deps, p, Op::Settings, json!({})).await
}

async fn templates(State(deps): State<Deps>, p: CurrentPrincipal) -> Response {
    call(deps, p, Op::Templates, json!({})).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}

async fn template(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<Name>,
) -> Response {
    call(
        deps,
        p,
        Op::Template,
        json!({"template_id":id,"name":q.name}),
    )
    .await
}

async fn prompt(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Path(name): Path<String>,
) -> Response {
    call(deps, p, Op::Prompt, json!({"name":name})).await
}

async fn list(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Query(q): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    call(deps, p, Op::List, json!(q)).await
}

async fn create(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Json(body): Json<Value>,
) -> Response {
    call(deps, p, Op::Create, body).await
}

async fn session(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Path(id): Path<String>,
) -> Response {
    call(deps, p, Op::Get, json!({"id":id})).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    workspace_id: String,
}

async fn cancel(
    State(deps): State<Deps>,
    p: CurrentPrincipal,
    Path(id): Path<String>,
    Json(ws): Json<Workspace>,
) -> Response {
    call(
        deps,
        p,
        Op::Cancel,
        json!({"id":id,"workspace_id":ws.workspace_id}),
    )
    .await
}
