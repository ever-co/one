//! The REST surface under `/v1/builds` (spec 032 decision 35). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{OneError, Principal};
use ever_one_http_api::{ApiError, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};

use crate::Deps;

/// `(method, path under /v1/builds, action)` of every route.
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "", "builds.list"),
    ("post", "", "builds.start"),
    ("get", "/{build}", "builds.get"),
    ("post", "/{build}/cancel", "builds.cancel"),
    ("get", "/{build}/logs", "builds.logs"),
    ("post", "/detect", "builds.detect"),
    ("post", "/eject", "builds.eject"),
    ("post", "/cache/prune", "builds.cache_prune"),
];

#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

type Answer<T> = Result<T, ApiError>;

impl Http {
    async fn run(&self, principal: &Principal, name: &str, input: Value) -> Answer<Value> {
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
            .map_err(|why| ApiError::from(OneError::invalid(why)))?;
        Ok(action
            .run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            )
            .await?)
    }
}

async fn list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let mut input = Map::new();
    for key in ["resource", "before"] {
        if let Some(v) = q.get(key) {
            input.insert(key.into(), Value::String(v.clone()));
        }
    }
    if let Some(limit) = q.get("limit") {
        let n: i64 = limit
            .parse()
            .map_err(|_| ApiError::from(OneError::invalid("limit is a number")))?;
        input.insert("limit".into(), json!(n));
    }
    h.run(&p, "builds.list", Value::Object(input))
        .await
        .map(Json)
}

async fn start(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "builds.start", body).await?;
    let status = if out["replayed"] == true {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(out)))
}

async fn show(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "builds.get", json!({ "build": id }))
        .await
        .map(Json)
}

async fn cancel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "builds.cancel", json!({ "build": id }))
        .await
        .map(Json)
}

async fn logs(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let mut input = Map::new();
    input.insert("build".into(), Value::String(id));
    for key in ["after", "limit"] {
        if let Some(v) = q.get(key) {
            let n: i64 = v
                .parse()
                .map_err(|_| ApiError::from(OneError::invalid(format!("{key} is a number"))))?;
            input.insert(key.into(), json!(n));
        }
    }
    h.run(&p, "builds.logs", Value::Object(input))
        .await
        .map(Json)
}

async fn detect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "builds.detect", body).await.map(Json)
}

async fn cache_prune(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Option<Json<Value>>,
) -> Answer<Json<Value>> {
    let input = body.map_or_else(|| json!({}), |Json(b)| b);
    h.run(&p, "builds.cache_prune", input).await.map(Json)
}

async fn eject(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "builds.eject", body).await.map(Json)
}

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/", get(list).post(start))
        .route("/{build}", get(show))
        .route("/{build}/cancel", post(cancel))
        .route("/{build}/logs", get(logs))
        .route("/detect", post(detect))
        .route("/eject", post(eject))
        .route("/cache/prune", post(cache_prune))
        .with_state(h)
}

/// The `OpenAPI` fragment: one operation per route; a body is the action's schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let mut schema = action.input_schema();
        let mut params = Vec::new();
        if path.contains("{build}") {
            params.push(json!({ "name": "build", "in": "path", "required": true, "schema": { "type": "string" } }));
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.remove("build");
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|r| r != "build");
            }
        }
        if *name == "builds.logs" {
            for q in ["after", "limit"] {
                params.push(json!({ "name": q, "in": "query", "required": false, "schema": { "type": "integer" } }));
            }
        }
        if *method == "get" && path.is_empty() {
            for (q, kind) in [
                ("resource", "string"),
                ("before", "string"),
                ("limit", "integer"),
            ] {
                params.push(json!({ "name": q, "in": "query", "required": false, "schema": { "type": kind } }));
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["builds"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done (a start with a key seen before answers its build)." },
                "201": { "description": "Started." },
                "400": { "description": "Invalid input, or a resource that cannot be built." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "429": { "description": "Too many builds waiting or running in this workspace." }
            }
        });
        if matches!(*name, "builds.start" | "builds.detect" | "builds.eject") {
            operation["requestBody"] = json!({ "required": true, "content": { "application/json": { "schema": schema } } });
        }
        let entry = paths
            .entry(format!("/v1/builds{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "builds", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
