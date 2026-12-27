//! The REST surface under `/v1/databases` (spec 035 §3.12). Each route is one action, run with
//! the action's own permission and schema check.

use std::sync::Arc;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};

/// What the routes need.
#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) pool: sqlx::PgPool,
    pub(crate) tenancy: ever_one_tenancy::TenancyAuthorizer,
    pub(crate) engines: Arc<dyn Action>,
    pub(crate) acknowledge: Arc<dyn Action>,
    pub(crate) acknowledged: Arc<dyn Action>,
}

impl Http {
    async fn run(
        &self,
        principal: &ever_one_core::Principal,
        action: &dyn Action,
        input: Value,
    ) -> ApiResult<Value> {
        let access =
            Access::require(&self.pool, &self.tenancy, principal, action.permission()).await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| ApiError::invalid(format!("invalid-input: {why}")))?;
        action
            .run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            )
            .await
            .map_err(|e: OneError| ApiError::from(e))
    }
}

async fn engines(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let action = Arc::clone(&h.engines);
    h.run(&p, action.as_ref(), json!({})).await.map(Json)
}

async fn acknowledge(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let action = Arc::clone(&h.acknowledge);
    h.run(&p, action.as_ref(), body).await.map(Json)
}

async fn acknowledged(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    let action = Arc::clone(&h.acknowledged);
    h.run(&p, action.as_ref(), json!({})).await.map(Json)
}

/// The routes, relative to `/v1/databases`, with the action each one runs.
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/engines", "databases.engines.list"),
    ("get", "/licences", "databases.licences.list"),
    ("post", "/licences", "databases.licences.acknowledge"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/engines", get(engines))
        .route("/licences", get(acknowledged).post(acknowledge))
        .with_state(h)
}

/// The `OpenAPI` fragment: one operation per route.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let operation = json!({
            "operationId": name,
            "tags": ["databases"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": [],
            "responses": {
                "200": { "description": "Done." },
                "403": { "description": "Missing permission." }
            }
        });
        let entry = paths
            .entry(format!("/v1/databases{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "databases", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
