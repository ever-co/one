//! The REST surface under `/v1/kubernetes` (spec 028 §5). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};

use crate::Deps;

#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

/// A refusal with the machine-readable reason its message starts with.
fn problem(e: OneError) -> ApiError {
    const REASONS: &[&str] = &[
        "refused-kubeconfig",
        "network-refused",
        "unreachable",
        "unsupported-mode",
        "name-taken",
        "already-attached",
        "server-changed",
        "needs-reconnect",
        "invalid-credential",
        "invalid-input",
    ];
    let reason = match &e {
        OneError::Conflict(d)
        | OneError::Invalid(d)
        | OneError::Forbidden(d)
        | OneError::NotConfigured(d) => d
            .split_once(':')
            .and_then(|(r, _)| REASONS.iter().find(|known| **known == r).copied()),
        _ => None,
    };
    let error = ApiError::from(e);
    match reason {
        Some(r) => error.with_reason(r),
        None => error,
    }
}

impl Http {
    async fn run(
        &self,
        principal: &ever_one_core::Principal,
        name: &str,
        input: Value,
    ) -> ApiResult<Value> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| ApiError::from(OneError::not_found(format!("action `{name}`"))))?;
        let access = Access::require(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.permission(),
        )
        .await?;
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
            .map_err(problem)
    }
}

async fn clusters(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.clusters", json!({})).await.map(Json)
}

async fn attach(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "kubernetes.attach", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn cluster(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.cluster", json!({ "cluster": id }))
        .await
        .map(Json)
}

async fn update(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::invalid("invalid-input: the body is an object"));
    };
    if input.contains_key("cluster") {
        return Err(ApiError::invalid("invalid-input: `cluster` is the path's"));
    }
    input.insert("cluster".into(), Value::String(id));
    h.run(&p, "kubernetes.update", Value::Object(input))
        .await
        .map(Json)
}

async fn validate(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.validate", json!({ "cluster": id }))
        .await
        .map(Json)
}

async fn detach(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::invalid("invalid-input: the body is an object"));
    };
    if input.contains_key("cluster") {
        return Err(ApiError::invalid("invalid-input: `cluster` is the path's"));
    }
    input.insert("cluster".into(), Value::String(id));
    h.run(&p, "kubernetes.detach", Value::Object(input))
        .await
        .map(Json)
}

async fn gitops_targets(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = Map::new();
    if let Some(scope) = q.get("scope") {
        input.insert("scope".into(), Value::String(scope.clone()));
    }
    h.run(&p, "kubernetes.gitops_targets", Value::Object(input))
        .await
        .map(Json)
}

async fn gitops_attach(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    h.run(&p, "kubernetes.gitops_attach", body)
        .await
        .map(|v| (StatusCode::CREATED, Json(v)))
}

async fn gitops_target(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.gitops_target", json!({ "target": id }))
        .await
        .map(Json)
}

async fn gitops_update(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::invalid("invalid-input: the body is an object"));
    };
    if input.contains_key("target") {
        return Err(ApiError::invalid("invalid-input: `target` is the path's"));
    }
    input.insert("target".into(), Value::String(id));
    h.run(&p, "kubernetes.gitops_update", Value::Object(input))
        .await
        .map(Json)
}

async fn gitops_remove(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.gitops_remove", json!({ "target": id }))
        .await
        .map(Json)
}

async fn orphans(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "kubernetes.orphans", json!({ "cluster": id }))
        .await
        .map(Json)
}

async fn render(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = Map::new();
    input.insert("resource".into(), Value::String(id));
    for key in ["release", "cluster"] {
        if let Some(value) = q.get(key) {
            input.insert(key.into(), Value::String(value.clone()));
        }
    }
    h.run(&p, "kubernetes.render", Value::Object(input))
        .await
        .map(Json)
}

async fn rbac(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = Map::new();
    input.insert("cluster".into(), Value::String(id));
    if let Some(scope) = q.get("scope") {
        input.insert("scope".into(), Value::String(scope.clone()));
    }
    h.run(&p, "kubernetes.rbac", Value::Object(input))
        .await
        .map(Json)
}

/// The routes, relative to `/v1/kubernetes`, with the action each one runs (the `OpenAPI`
/// fragment and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/clusters", "kubernetes.clusters"),
    ("post", "/clusters", "kubernetes.attach"),
    ("get", "/clusters/{cluster}", "kubernetes.cluster"),
    ("patch", "/clusters/{cluster}", "kubernetes.update"),
    (
        "post",
        "/clusters/{cluster}/validate",
        "kubernetes.validate",
    ),
    ("get", "/clusters/{cluster}/rbac", "kubernetes.rbac"),
    ("get", "/clusters/{cluster}/orphans", "kubernetes.orphans"),
    ("post", "/clusters/{cluster}/detach", "kubernetes.detach"),
    ("get", "/gitops", "kubernetes.gitops_targets"),
    ("post", "/gitops", "kubernetes.gitops_attach"),
    ("get", "/gitops/{target}", "kubernetes.gitops_target"),
    ("patch", "/gitops/{target}", "kubernetes.gitops_update"),
    ("delete", "/gitops/{target}", "kubernetes.gitops_remove"),
    (
        "get",
        "/resources/{resource}/manifests",
        "kubernetes.render",
    ),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/clusters", get(clusters).post(attach))
        .route("/clusters/{cluster}", get(cluster).patch(update))
        .route("/clusters/{cluster}/validate", post(validate))
        .route("/clusters/{cluster}/rbac", get(rbac))
        .route("/clusters/{cluster}/orphans", get(orphans))
        .route("/clusters/{cluster}/detach", post(detach))
        .route("/gitops", get(gitops_targets).post(gitops_attach))
        .route(
            "/gitops/{target}",
            get(gitops_target)
                .patch(gitops_update)
                .delete(gitops_remove),
        )
        .route("/resources/{resource}/manifests", get(render))
        .with_state(h)
}

/// The `OpenAPI` fragment: one operation per route; a body or query is the action's schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let schema = action.input_schema();
        let in_path: Vec<&str> = path
            .split('/')
            .filter_map(|seg| seg.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        let mut params: Vec<Value> = in_path
            .iter()
            .map(|name| {
                json!({ "name": name, "in": "path", "required": true,
                        "schema": { "type": "string" } })
            })
            .collect();
        if *method == "get"
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            for (prop, def) in props {
                if !in_path.contains(&prop.as_str()) {
                    params.push(
                        json!({ "name": prop, "in": "query", "required": false, "schema": def }),
                    );
                }
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["kubernetes"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Attached; the attach program checks and discovers the cluster." },
                "400": { "description": "Invalid input, or a refused kubeconfig (problem+json with a reason: refused-kubeconfig, network-refused, unsupported-mode)." },
                "403": { "description": "Missing permission, or the plan does not include bringing a cluster." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Conflicts with the current state (name-taken, server-changed, needs-reconnect)." }
            }
        });
        if matches!(*method, "post" | "patch") && !path.ends_with("/validate") {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/kubernetes{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "kubernetes", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
