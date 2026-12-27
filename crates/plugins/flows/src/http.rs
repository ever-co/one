//! The REST surface under `/v1/flows` (spec 082 decision 12). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check; refusals are
//! problem documents with a `reason`, and an invalid document answers 422 with its `problems`.
//! Two routes are not actions: a hook's secret, revealed once, and a webhook trigger's address on
//! the root router (`/v1/hooks/flows/{hook}`), which a caller proves with the hook's secret.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, ClientIp, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};

use crate::Deps;
use crate::errors::{self, Problem};

#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

type Answer<T> = Result<T, Problem>;

impl Http {
    async fn run(
        &self,
        principal: &ever_one_core::Principal,
        name: &str,
        input: Value,
    ) -> Answer<Value> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| Problem::from(OneError::not_found(format!("action `{name}`"))))?;
        let access = Access::require(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.permission(),
        )
        .await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| Problem::from(errors::invalid(&why)))?;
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

/// A query string as an action's input: numbers as JSON, the rest as text (a value of the wrong
/// shape stays text, and the schema refuses it).
fn query_input(query: BTreeMap<String, String>) -> Value {
    let mut input = Map::new();
    for (key, value) in query {
        let typed = match key.as_str() {
            "limit" | "version" => value
                .parse::<i64>()
                .map_or(Value::String(value), Value::from),
            _ => Value::String(value),
        };
        input.insert(key, typed);
    }
    Value::Object(input)
}

/// A body (or a query) with the path's ids added (the body may not name others).
fn with_path(body: Option<Value>, ids: &[(&str, Value)]) -> Answer<Value> {
    let mut input = match body {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(Problem::from(errors::invalid("the body is a JSON object"))),
    };
    for (key, id) in ids {
        if input.get(*key).is_some_and(|v| v != id) {
            return Err(Problem::from(errors::invalid(&format!(
                "`{key}` is the path's"
            ))));
        }
        input.insert((*key).to_owned(), id.clone());
    }
    Ok(Value::Object(input))
}

async fn list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.list", query_input(q)).await.map(Json)
}

async fn create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    if body.get("workflow").is_some() {
        return Err(Problem::from(errors::invalid(
            "save a new version with PUT /v1/flows/{workflow}",
        )));
    }
    let out = h.run(&p, "flows.save", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn validate(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.validate", body).await.map(Json)
}

async fn import(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "flows.import", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn kinds(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.kinds", json!({})).await.map(Json)
}

async fn templates(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.templates.list", query_input(q))
        .await
        .map(Json)
}

async fn get_one(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let input = with_path(Some(query_input(q)), &[("workflow", Value::String(id))])?;
    h.run(&p, "flows.get", input).await.map(Json)
}

async fn update(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let input = with_path(Some(body), &[("workflow", Value::String(id))])?;
    h.run(&p, "flows.save", input).await.map(Json)
}

async fn delete(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.delete", json!({ "workflow": id }))
        .await
        .map(Json)
}

async fn pause(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Answer<Json<Value>> {
    let input = with_path(body.map(|Json(v)| v), &[("workflow", Value::String(id))])?;
    h.run(&p, "flows.pause", input).await.map(Json)
}

async fn resume(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.resume", json!({ "workflow": id }))
        .await
        .map(Json)
}

async fn versions(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.versions.list", json!({ "workflow": id }))
        .await
        .map(Json)
}

async fn version(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((id, version)): Path<(String, String)>,
) -> Answer<Json<Value>> {
    let version = version
        .parse::<i64>()
        .map_or(Value::String(version), Value::from);
    h.run(
        &p,
        "flows.versions.get",
        json!({ "workflow": id, "version": version }),
    )
    .await
    .map(Json)
}

/// `POST /{workflow}/hooks/{hook}/secret`: a webhook trigger's secret, once (REST only: an
/// action's answer would reach the assistant and MCP clients).
async fn reveal(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((workflow, hook)): Path<(String, String)>,
) -> Answer<Json<Value>> {
    let access = Access::require(&h.deps.pool, &h.deps.tenancy, &p, "flows:write").await?;
    Ok(Json(
        crate::hooks::reveal(
            &h.deps,
            &access.principal,
            access.workspace,
            &workflow,
            &hook,
        )
        .await?,
    ))
}

async fn rotate(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((workflow, hook)): Path<(String, String)>,
) -> Answer<Json<Value>> {
    h.run(
        &p,
        "flows.hooks.rotate",
        json!({ "workflow": workflow, "hook": hook }),
    )
    .await
    .map(Json)
}

/// `POST /v1/hooks/flows/{hook}`, on the root router: no session, the hook's own proof
/// (`crate::hooks`). A query string is never read.
async fn hook_called(
    State(deps): State<Deps>,
    Path(hook): Path<String>,
    ip: ClientIp,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let call = crate::hooks::Call {
        timestamp: header("x-ever-timestamp"),
        signature: header("x-ever-signature-256"),
        delivery: header("x-ever-delivery"),
    };
    match crate::hooks::called(&deps, &hook, &ip.rate_key(), &call, &body).await {
        Ok(called) => {
            let (status, body) = called.answer();
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(body)).into_response()
        }
        Err(e) => ApiError::from(e).into_response(),
    }
}

async fn export(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let input = with_path(Some(query_input(q)), &[("workflow", Value::String(id))])?;
    h.run(&p, "flows.export", input).await.map(Json)
}

async fn run_now(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Answer<(StatusCode, Json<Value>)> {
    let input = with_path(body.map(|Json(v)| v), &[("workflow", Value::String(id))])?;
    let out = h.run(&p, "flows.run", input).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn runs_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.runs.list", query_input(q)).await.map(Json)
}

async fn run_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.runs.get", json!({ "run": run }))
        .await
        .map(Json)
}

async fn run_logs(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let input = with_path(Some(query_input(q)), &[("run", Value::String(run))])?;
    h.run(&p, "flows.runs.logs", input).await.map(Json)
}

async fn run_cancel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "flows.cancel", json!({ "run": run }))
        .await
        .map(Json)
}

async fn run_replay(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
    body: Option<Json<Value>>,
) -> Answer<(StatusCode, Json<Value>)> {
    let input = with_path(body.map(|Json(v)| v), &[("run", Value::String(run))])?;
    let out = h.run(&p, "flows.replay", input).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn run_approve(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let input = with_path(Some(body), &[("run", Value::String(run))])?;
    h.run(&p, "flows.runs.approve", input).await.map(Json)
}

/// The routes, relative to `/v1/flows`, with the action each one runs (the `OpenAPI` fragment
/// and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "", "flows.list"),
    ("post", "", "flows.save"),
    ("post", "/validate", "flows.validate"),
    ("post", "/import", "flows.import"),
    ("get", "/kinds", "flows.kinds"),
    ("get", "/templates", "flows.templates.list"),
    ("get", "/{workflow}", "flows.get"),
    ("put", "/{workflow}", "flows.save"),
    ("delete", "/{workflow}", "flows.delete"),
    ("post", "/{workflow}/pause", "flows.pause"),
    ("post", "/{workflow}/resume", "flows.resume"),
    (
        "post",
        "/{workflow}/hooks/{hook}/rotate",
        "flows.hooks.rotate",
    ),
    ("get", "/{workflow}/versions", "flows.versions.list"),
    (
        "get",
        "/{workflow}/versions/{version}",
        "flows.versions.get",
    ),
    ("get", "/{workflow}/export", "flows.export"),
    ("post", "/{workflow}/run", "flows.run"),
    ("get", "/runs", "flows.runs.list"),
    ("get", "/runs/{run}", "flows.runs.get"),
    ("get", "/runs/{run}/logs", "flows.runs.logs"),
    ("post", "/runs/{run}/cancel", "flows.cancel"),
    ("post", "/runs/{run}/replay", "flows.replay"),
    ("post", "/runs/{run}/approve", "flows.runs.approve"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/", get(list).post(create))
        .route("/validate", post(validate))
        .route("/import", post(import))
        .route("/kinds", get(kinds))
        .route("/templates", get(templates))
        .route("/{workflow}", get(get_one).put(update).delete(delete))
        .route("/{workflow}/pause", post(pause))
        .route("/{workflow}/resume", post(resume))
        .route("/{workflow}/versions", get(versions))
        .route("/{workflow}/versions/{version}", get(version))
        .route("/{workflow}/export", get(export))
        .route("/{workflow}/run", post(run_now))
        .route("/runs", get(runs_list))
        .route("/runs/{run}", get(run_get))
        .route("/runs/{run}/logs", get(run_logs))
        .route("/runs/{run}/cancel", post(run_cancel))
        .route("/runs/{run}/replay", post(run_replay))
        .route("/runs/{run}/approve", post(run_approve))
        .route("/{workflow}/hooks/{hook}/secret", post(reveal))
        .route("/{workflow}/hooks/{hook}/rotate", post(rotate))
        .with_state(h)
}

/// The routes on the root router: a webhook trigger's address, its body at most
/// [`crate::hooks::MAX_BODY`] (413 past it).
pub(crate) fn root_router(deps: Deps) -> Router {
    Router::new()
        .route(
            "/v1/hooks/flows/{hook}",
            post(hook_called).layer(DefaultBodyLimit::max(crate::hooks::MAX_BODY)),
        )
        .with_state(deps)
}

/// The routes that are not actions, into the `OpenAPI` fragment's `paths`.
fn rest_only(paths: &mut Map<String, Value>) {
    // The REST-only routes: a secret never travels through the action layer, and a webhook's
    // caller proves itself with the hook's secret, not a session.
    paths.insert(
        "/v1/flows/{workflow}/hooks/{hook}/secret".to_owned(),
        json!({ "post": {
            "operationId": "flows.hooks.reveal",
            "tags": ["flows"],
            "summary": "Reveal a webhook trigger's secret, once. Not an action: the secret never reaches the assistant or an MCP client.",
            "description": "Needs `flows:write`. The first call answers the secret; later ones answer 409 `secret_revealed`.",
            "parameters": [
                { "name": "workflow", "in": "path", "required": true, "schema": { "type": "string" } },
                { "name": "hook", "in": "path", "required": true, "schema": { "type": "string" } }
            ],
            "responses": {
                "200": { "description": "The secret." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Shown once already (`secret_revealed`)." }
            }
        } }),
    );
    paths.insert(
        "/v1/hooks/flows/{hook}".to_owned(),
        json!({ "post": {
            "operationId": "flows.hooks.call",
            "tags": ["flows"],
            "summary": "Start a webhook trigger's workflow. No session: the call signs a timestamp, its delivery id if any, and its body with the hook's secret.",
            "description": "Headers `X-Ever-Timestamp` (Unix seconds, within five minutes) and `X-Ever-Signature-256: sha256=<hex HMAC-SHA256(secret, timestamp + \".\" + body)>`, or of `timestamp + \".\" + delivery + \".\" + body` with the optional `X-Ever-Delivery` (1 to 128 of A-Z a-z 0-9 . _ : -): one run per delivery, else per signed request. The body is empty or a JSON object of at most 64 KiB; the keys the trigger lists in `fields` reach the run as `trigger.body.<key>`, each a string of at most 1 KiB. 60 calls a minute per hook.",
            "parameters": [
                { "name": "hook", "in": "path", "required": true, "schema": { "type": "string" } }
            ],
            "requestBody": { "required": false, "content": { "application/json": { "schema": { "type": "object" } } } },
            "responses": {
                "202": { "description": "What came of the start: `result` (`run`, `skipped`, `refused`, `duplicate`, `ignored`), `run` and, for a run that did not start, the reason's code." },
                "400": { "description": "The body is not a JSON object, a listed key is not a string of at most 1 KiB, or the delivery id is not as described." },
                "401": { "description": "The signature or the timestamp does not hold; nothing starts." },
                "404": { "description": "No such hook, or its workflow is gone." },
                "413": { "description": "The body is over 64 KiB." },
                "429": { "description": "Over 60 calls a minute for this hook, or the caller's address is blocked after ten failed proofs within a minute (for 15 minutes)." }
            }
        } }),
    );
}

/// The `OpenAPI` fragment: one operation per route; a body or query is the action's schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let schema = action.input_schema();
        let mut params = Vec::new();
        for segment in ["workflow", "version", "run", "hook"] {
            if path.contains(&format!("{{{segment}}}")) {
                params.push(json!({ "name": segment, "in": "path", "required": true,
                                    "schema": { "type": "string" } }));
            }
        }
        if *method == "get"
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            for (prop, def) in props {
                if !path.contains(&format!("{{{prop}}}")) {
                    params.push(
                        json!({ "name": prop, "in": "query", "required": false, "schema": def }),
                    );
                }
            }
        }
        let mut operation = json!({
            "operationId": format!("{name}{}", if *method == "put" { ".version" } else { "" }),
            "tags": ["flows"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Created (a new workflow)." },
                "400": { "description": "Invalid input (problem+json, reason `invalid_input`)." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "The workflow was deleted (`workflow_deleted`)." },
                "422": { "description": "The document has problems (`document_invalid`, with `problems`: code, path, step, message)." }
            }
        });
        // A body for every write but `resume`, whose only input is the path's id; `pause` takes
        // an optional reason.
        if matches!(*method, "post" | "put")
            && !path.ends_with("/resume")
            && !path.ends_with("/cancel")
            && !path.ends_with("/rotate")
        {
            operation["requestBody"] = json!({
                "required": !["/pause", "/run", "/replay"].iter().any(|end| path.ends_with(end)),
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/flows{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    rest_only(&mut paths);
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "flows", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn a_path_id_joins_the_body_and_a_different_one_is_refused() {
        let id = Value::String("wfl_1".into());
        assert_eq!(
            super::with_path(Some(json!({ "text": "x" })), &[("workflow", id.clone())]).unwrap(),
            json!({ "text": "x", "workflow": "wfl_1" })
        );
        assert!(
            super::with_path(
                Some(json!({ "workflow": "wfl_2" })),
                &[("workflow", id.clone())]
            )
            .is_err()
        );
        assert!(super::with_path(Some(json!([1])), &[("workflow", id)]).is_err());
        let q = [("version", "3"), ("format", "yaml")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(
            super::query_input(q),
            json!({ "version": 3, "format": "yaml" })
        );
    }
}
