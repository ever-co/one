//! The REST surface under `/v1/resources` (spec 022 / H01 decision 20). Each route is one action
//! of [`crate::actions`]: the route turns its path, query and body into the action's input and
//! runs it with the action's own permission and schema check, so REST, `/v1/actions`, MCP and the
//! CLI are one implementation. No route accepts a resource's `status` (decision 10: only programs
//! write it).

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

/// The router's state: the plugin's dependencies and its actions by name.
#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

/// A refusal with the spec's machine-readable reason where one applies (decision 30).
pub(crate) fn problem(e: OneError) -> ApiError {
    let reason = match &e {
        OneError::Conflict(detail) if detail.starts_with("prevent_destroy_set") => {
            Some("prevent_destroy_set")
        }
        // Spec 080 / H59: the plugin that registered the kind keeps the resource.
        OneError::Conflict(detail) if detail.starts_with("managed-elsewhere") => {
            Some("managed_elsewhere")
        }
        _ => None,
    };
    let error = ApiError::from(e);
    match reason {
        Some(r) => error.with_reason(r),
        None => error,
    }
}

impl Http {
    /// Runs `name` for the principal in its active workspace: the action's permission, then its
    /// input schema, then the action.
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
        let access = Access::for_action(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.as_ref(),
            &input,
        )
        .await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| ApiError::invalid(format!("invalid-input: {why}")))?;
        ever_one_plugin_api::actions::on_object(
            access.scope.clone(),
            action.run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            ),
        )
        .await
        .map_err(problem)
    }
}

/// A query string as an action's input: `deleted` and `limit` are typed, the rest strings.
fn query_input(query: BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (k, v) in query {
        let value = match k.as_str() {
            "deleted" | "instances" => Value::Bool(v == "true" || v == "1"),
            "limit" => v.parse::<i64>().map_or(Value::String(v), Value::from),
            _ => Value::String(v),
        };
        map.insert(k, value);
    }
    Value::Object(map)
}

/// A body with the path's id added under `key` (the body may not name another one).
fn with_id(body: Option<Json<Value>>, key: &str, id: String) -> ApiResult<Value> {
    let mut input = match body.map(|Json(v)| v) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(ApiError::invalid("the body is a JSON object")),
    };
    if input
        .get(key)
        .is_some_and(|v| v != &Value::String(id.clone()))
    {
        return Err(ApiError::invalid(format!("`{key}` is the path's")));
    }
    input.insert(key.to_owned(), Value::String(id));
    Ok(Value::Object(input))
}

async fn list_environments(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.environments.list", query_input(q))
        .await
        .map(Json)
}

async fn create_environment(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "resources.environments.create", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn get_environment(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "resources.environments.get",
        json!({ "environment": id }),
    )
    .await
    .map(Json)
}

async fn update_environment(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "resources.environments.update",
        with_id(body, "environment", id)?,
    )
    .await
    .map(Json)
}

async fn delete_environment(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "resources.environments.delete",
        json!({ "environment": id }),
    )
    .await
    .map(Json)
}

async fn kinds(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.kinds", json!({})).await.map(Json)
}

async fn list_resources(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.list", query_input(q)).await.map(Json)
}

async fn create_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "resources.create", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn get_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.get", json!({ "resource": id }))
        .await
        .map(Json)
}

async fn update_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.update", with_id(body, "resource", id)?)
        .await
        .map(Json)
}

async fn delete_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let no_export = q.get("no_export").is_some_and(|v| v == "true" || v == "1");
    let mut input = json!({ "resource": id, "no_export": no_export });
    // The resource's name, typed again, with `no_export` for a kind that holds data.
    if let Some(confirm) = q.get("confirm") {
        input["confirm"] = json!(confirm);
    }
    h.run(&p, "resources.delete", input).await.map(Json)
}

async fn move_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.move", with_id(body, "resource", id)?)
        .await
        .map(Json)
}

async fn clone_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "resources.clone", with_id(body, "resource", id)?)
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn restore_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.restore", json!({ "resource": id }))
        .await
        .map(Json)
}

async fn plan_resource(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.plan", with_id(body, "resource", id)?)
        .await
        .map(Json)
}

async fn list_processes(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.processes", json!({ "resource": id }))
        .await
        .map(Json)
}

async fn list_releases(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.releases.list", json!({ "resource": id }))
        .await
        .map(Json)
}

async fn get_release(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.releases.get", json!({ "release": id }))
        .await
        .map(Json)
}

async fn import(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.import", body).await.map(Json)
}

async fn export(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.export", body).await.map(Json)
}

async fn export_query(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "resources.export", query_input(q))
        .await
        .map(Json)
}

/// The routes, relative to `/v1/resources`, with the action each one runs (the `OpenAPI`
/// fragment and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/environments", "resources.environments.list"),
    ("post", "/environments", "resources.environments.create"),
    (
        "get",
        "/environments/{environment}",
        "resources.environments.get",
    ),
    (
        "patch",
        "/environments/{environment}",
        "resources.environments.update",
    ),
    (
        "delete",
        "/environments/{environment}",
        "resources.environments.delete",
    ),
    ("get", "/kinds", "resources.kinds"),
    ("get", "", "resources.list"),
    ("post", "", "resources.create"),
    ("get", "/{resource}", "resources.get"),
    ("patch", "/{resource}", "resources.update"),
    ("delete", "/{resource}", "resources.delete"),
    ("post", "/{resource}/move", "resources.move"),
    ("post", "/{resource}/clone", "resources.clone"),
    ("post", "/{resource}/restore", "resources.restore"),
    ("post", "/{resource}/plan", "resources.plan"),
    ("get", "/{resource}/processes", "resources.processes"),
    ("get", "/{resource}/releases", "resources.releases.list"),
    ("get", "/releases/{release}", "resources.releases.get"),
    ("post", "/import", "resources.import"),
    ("post", "/export", "resources.export"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/", get(list_resources).post(create_resource))
        .route("/kinds", get(kinds))
        .route(
            "/environments",
            get(list_environments).post(create_environment),
        )
        .route(
            "/environments/{environment}",
            get(get_environment)
                .patch(update_environment)
                .delete(delete_environment),
        )
        .route(
            "/{resource}",
            get(get_resource)
                .patch(update_resource)
                .delete(delete_resource),
        )
        .route("/{resource}/move", post(move_resource))
        .route("/{resource}/clone", post(clone_resource))
        .route("/{resource}/restore", post(restore_resource))
        .route("/{resource}/plan", post(plan_resource))
        .route("/{resource}/processes", get(list_processes))
        .route("/{resource}/releases", get(list_releases))
        .route("/releases/{release}", get(get_release))
        .route("/import", post(import))
        .route("/export", post(export).get(export_query))
        .with_state(h)
}

/// The `OpenAPI` fragment: one operation per route, its request body the action's input schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let full = format!("/v1/resources{path}");
        let mut params = Vec::new();
        for id in ["environment", "resource", "release"] {
            if path.contains(&format!("{{{id}}}")) {
                params.push(json!({ "name": id, "in": "path", "required": true,
                                     "schema": { "type": "string" } }));
            }
        }
        let schema = action.input_schema();
        if matches!(*method, "get" | "delete") && !path.contains('{') {
            // Query parameters: the input schema's properties.
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                let required: Vec<&str> = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|r| r.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                for (name, prop) in props {
                    params.push(json!({ "name": name, "in": "query",
                                         "required": required.contains(&name.as_str()),
                                         "schema": prop }));
                }
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["resources"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "400": { "description": "Invalid input (problem+json)." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Conflicts with the current state (problem+json, with a reason where one applies)." }
            }
        });
        if matches!(*method, "post" | "patch") {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(full)
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "resources", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
