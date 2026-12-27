//! The variables' REST surface (spec 030 / H09 decision 28), under the plugin's `/v1/secrets`:
//!
//! - `GET|POST /variables?workspace=true|project={slug}|environment={env_…}|resource={res_…}`
//!   (`&environment_name=` narrows a shared scope): list, and set at that place;
//! - `GET|DELETE /variables/{id}`, `POST /variables/{id}:rotate` (`{"confirm": "<NAME>"}`);
//! - `GET|POST /resources/{id}/variables`, `GET /resources/{id}/config[?phase=build]`,
//!   `PUT /resources/{id}/settings`;
//! - `POST /variables:import?<place>` and `POST /resources/{id}/variables:import` (a `.env` text;
//!   a dry run unless `"apply": true`), `GET|POST /resources/{id}/variables:export`
//!   (`format=env|json`, `phase=`);
//! - `GET|POST /bindings` (list; bind or change by label), `DELETE /bindings/{label or id}`,
//!   `GET /bindings/{label or id}/keys?path=` (key names only).
//!
//! Each route is one action of [`crate::actions`], run with the action's own permission and input
//! schema, so REST, `/v1/actions`, MCP and the CLI are one implementation. The one exception is
//! `POST /resources/{id}/variables:export` with `"secrets": true` (decision 25, R81): secret
//! values leave only through this route, to a browser session with `secrets:manage`, and no
//! action can ask for them.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::{OneError, Principal};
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

impl Http {
    async fn run(&self, principal: &Principal, name: &str, input: Value) -> ApiResult<Value> {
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
        .map_err(ApiError::from)
    }
}

/// A place from the query string: `workspace` is a flag, the rest strings.
fn place_query(query: BTreeMap<String, String>) -> ApiResult<Map<String, Value>> {
    let mut map = Map::new();
    for (k, v) in query {
        match k.as_str() {
            "workspace" => {
                if !matches!(v.as_str(), "" | "true" | "1") {
                    return Err(ApiError::invalid(
                        "`workspace` is a flag (`workspace=true`)",
                    ));
                }
                map.insert(k, Value::Bool(true));
            }
            "project" | "environment" | "resource" | "environment_name" | "phase" => {
                map.insert(k, Value::String(v));
            }
            _ => return Err(ApiError::invalid(format!("unknown parameter `{k}`"))),
        }
    }
    Ok(map)
}

/// A body object merged with the path's or query's fields (the body may not contradict them).
fn merged(body: Option<Json<Value>>, fixed: Map<String, Value>) -> ApiResult<Value> {
    let mut input = match body.map(|Json(v)| v) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(ApiError::invalid("the body is a JSON object")),
    };
    for (k, v) in fixed {
        if input.get(&k).is_some_and(|existing| existing != &v) {
            return Err(ApiError::invalid(format!(
                "`{k}` is given by the path or query"
            )));
        }
        input.insert(k, v);
    }
    Ok(Value::Object(input))
}

fn one(key: &str, value: String) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.to_owned(), Value::String(value));
    map
}

async fn list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let input = Value::Object(place_query(q)?);
    h.run(&p, "variables.list", input).await.map(Json)
}

async fn set(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, place_query(q)?)?;
    h.run(&p, "variables.set", input).await.map(Json)
}

async fn get_one(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "variables.get", Value::Object(one("id", id)))
        .await
        .map(Json)
}

async fn unset(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "variables.unset", Value::Object(one("id", id)))
        .await
        .map(Json)
}

/// `POST /variables/{id}:rotate`.
async fn rotate(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let Some(id) = id.strip_suffix(":rotate") else {
        return Err(ApiError::from(OneError::not_found(
            "no such operation on a variable",
        )));
    };
    let input = merged(body, one("id", id.to_owned()))?;
    h.run(&p, "variables.rotate", input).await.map(Json)
}

async fn resource_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "variables.list", Value::Object(one("resource", id)))
        .await
        .map(Json)
}

async fn resource_set(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, one("resource", id))?;
    h.run(&p, "variables.set", input).await.map(Json)
}

/// `POST /variables:import?<place>`.
async fn import(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, place_query(q)?)?;
    h.run(&p, "variables.import", input).await.map(Json)
}

/// `POST /resources/{id}/variables:import`.
async fn resource_import(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, one("resource", id))?;
    h.run(&p, "variables.import", input).await.map(Json)
}

/// `GET /resources/{id}/variables:export[?format=env|json][&phase=build]`.
async fn resource_export(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = one("resource", id);
    for (k, v) in q {
        if !matches!(k.as_str(), "format" | "phase") {
            return Err(ApiError::invalid(format!("unknown parameter `{k}`")));
        }
        input.insert(k, Value::String(v));
    }
    h.run(&p, "variables.export", Value::Object(input))
        .await
        .map(Json)
}

/// `POST /resources/{id}/variables:export`: the same export; with `"secrets": true`, the secret
/// values too (decision 25).
async fn resource_export_post(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let mut input = merged(body, one("resource", id))?;
    let secrets = match input.as_object_mut().and_then(|m| m.remove("secrets")) {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err(ApiError::invalid("`secrets` is `true` or `false`")),
    };
    if !secrets {
        return h.run(&p, "variables.export", input).await.map(Json);
    }
    // Not an action: no key, tool or assistant can ask for secret values.
    let access = Access::require(&h.deps.pool, &h.deps.tenancy, &p, "secrets:manage").await?;
    let input: crate::envfile::ExportInput = serde_json::from_value(input)
        .map_err(|e| ApiError::invalid(format!("invalid-input: {e}")))?;
    let actor = crate::ops::Actor {
        principal: access.principal,
        workspace: access.workspace,
    };
    crate::envfile::export_with_secrets(&h.deps, &actor, &input)
        .await
        .map(Json)
        .map_err(ApiError::from)
}

async fn resource_config(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = one("resource", id);
    if let Some(phase) = q.get("phase") {
        input.insert("phase".into(), Value::String(phase.clone()));
    }
    h.run(&p, "variables.resolve", Value::Object(input))
        .await
        .map(Json)
}

async fn resource_settings(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, one("resource", id))?;
    h.run(&p, "variables.settings", input).await.map(Json)
}

async fn bindings(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "secrets.bindings", Value::Object(Map::new()))
        .await
        .map(Json)
}

async fn bind(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let input = merged(body, Map::new())?;
    h.run(&p, "secrets.bind", input).await.map(Json)
}

async fn unbind(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(binding): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "secrets.unbind", Value::Object(one("binding", binding)))
        .await
        .map(Json)
}

async fn binding_keys(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(binding): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut input = one("binding", binding);
    input.insert(
        "path".into(),
        Value::String(q.get("path").cloned().unwrap_or_default()),
    );
    h.run(&p, "secrets.keys", Value::Object(input))
        .await
        .map(Json)
}

/// The routes, relative to `/v1/secrets`: the method, the path, the action each one runs and
/// its operation id (an action reached by two routes has two). The `OpenAPI` fragment and a
/// test read this table.
pub(crate) const ROUTES: &[(&str, &str, &str, &str)] = &[
    ("get", "/variables", "variables.list", "variables.list"),
    ("post", "/variables", "variables.set", "variables.set"),
    ("get", "/variables/{id}", "variables.get", "variables.get"),
    (
        "delete",
        "/variables/{id}",
        "variables.unset",
        "variables.unset",
    ),
    (
        "post",
        "/variables/{id}:rotate",
        "variables.rotate",
        "variables.rotate",
    ),
    (
        "post",
        "/variables:import",
        "variables.import",
        "variables.import",
    ),
    (
        "get",
        "/resources/{id}/variables",
        "variables.list",
        "variables.list_of_resource",
    ),
    (
        "post",
        "/resources/{id}/variables",
        "variables.set",
        "variables.set_on_resource",
    ),
    (
        "post",
        "/resources/{id}/variables:import",
        "variables.import",
        "variables.import_to_resource",
    ),
    (
        "get",
        "/resources/{id}/variables:export",
        "variables.export",
        "variables.export",
    ),
    (
        "post",
        "/resources/{id}/variables:export",
        "variables.export",
        "variables.export_with_options",
    ),
    (
        "get",
        "/resources/{id}/config",
        "variables.resolve",
        "variables.resolve",
    ),
    (
        "put",
        "/resources/{id}/settings",
        "variables.settings",
        "variables.settings",
    ),
    ("get", "/bindings", "secrets.bindings", "secrets.bindings"),
    ("post", "/bindings", "secrets.bind", "secrets.bind"),
    (
        "delete",
        "/bindings/{binding}",
        "secrets.unbind",
        "secrets.unbind",
    ),
    (
        "get",
        "/bindings/{binding}/keys",
        "secrets.keys",
        "secrets.keys",
    ),
];

/// The input fields a route's path gives (they are not asked for again in the query or body).
fn path_fields(path: &str) -> &'static [&'static str] {
    if path.starts_with("/resources/{id}") {
        &[
            "resource",
            "workspace",
            "project",
            "environment",
            "environment_name",
        ]
    } else if path.starts_with("/variables/{id}") {
        &["id"]
    } else if path.starts_with("/bindings/{binding}") {
        &["binding"]
    } else {
        &[]
    }
}

/// The `OpenAPI` fragment: one operation per route, its parameters and request body the action's
/// input schema without what the path already says.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name, operation) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let mut params = Vec::new();
        for id in ["id", "binding"] {
            if path.contains(&format!("{{{id}}}")) {
                params.push(json!({ "name": id, "in": "path", "required": true,
                                     "schema": { "type": "string" } }));
            }
        }
        let fixed = path_fields(path);
        let mut schema = action.input_schema();
        if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            props.retain(|field, _| !fixed.contains(&field.as_str()));
        }
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|field| field.as_str().is_none_or(|f| !fixed.contains(&f)));
        }
        let mut description = format!("Action `{name}`; needs `{}`.", action.permission());
        let body = matches!(*method, "post" | "put");
        if body && path.ends_with(":export") {
            // Decision 25: the one way secret values leave, and not an action.
            schema["properties"]["secrets"] = json!({ "type": "boolean",
                "description": "Also write the secret values. Needs `secrets:manage` and a signed-in browser session (never an API key, a tool or the assistant); audited as `secrets.exported`." });
            description.push_str(
                " With `\"secrets\": true` the secret values are part of the answer: that needs \
                 `secrets:manage` and a browser session, and is audited.",
            );
        }
        if !body {
            // Query parameters: what is left of the input schema's properties.
            let required: Vec<String> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|r| {
                    r.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            for (field, prop) in schema
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                params.push(json!({ "name": field, "in": "query",
                                     "required": required.contains(field),
                                     "schema": prop }));
            }
        }
        let mut operation = json!({
            "operationId": operation,
            "tags": ["secrets"],
            "summary": action.description(),
            "description": description,
            "parameters": params,
            "responses": {
                "200": { "description": "Done. A secret's value is never part of an answer." },
                "400": { "description": "Invalid input (problem+json)." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Conflicts with the current state (problem+json, with a reason where one applies)." }
            }
        });
        if body {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/secrets{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "secrets", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

/// The variables' routes, merged into the plugin's router.
pub(crate) fn routes(h: Http) -> Router {
    Router::new()
        .route("/variables", get(list).post(set))
        .route("/variables/{id}", get(get_one).delete(unset).post(rotate))
        .route(
            "/resources/{id}/variables",
            get(resource_list).post(resource_set),
        )
        .route("/variables:import", axum::routing::post(import))
        .route(
            "/resources/{id}/variables:import",
            axum::routing::post(resource_import),
        )
        .route(
            "/resources/{id}/variables:export",
            get(resource_export).post(resource_export_post),
        )
        .route("/resources/{id}/config", get(resource_config))
        .route(
            "/resources/{id}/settings",
            axum::routing::put(resource_settings),
        )
        .route("/bindings", get(bindings).post(bind))
        .route("/bindings/{binding}", axum::routing::delete(unbind))
        .route("/bindings/{binding}/keys", get(binding_keys))
        .with_state(h)
}
