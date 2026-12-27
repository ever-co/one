//! The REST surface under `/v1/deploy-flow` (spec 083 decision 12). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::CurrentPrincipal;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};

use crate::Deps;
use crate::create::Refusal;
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

/// A query string as an action's input: numbers as JSON, the rest as text.
fn query_input(query: BTreeMap<String, String>) -> Value {
    let mut input = Map::new();
    for (key, value) in query {
        let typed = match key.as_str() {
            "limit" | "page" => value
                .parse::<i64>()
                .map_or(Value::String(value), Value::from),
            _ => Value::String(value),
        };
        input.insert(key, typed);
    }
    Value::Object(input)
}

async fn detect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "deploy-flow.detect", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn plan(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.plan", body).await.map(Json)
}

/// `POST /flows`: the create, with `Idempotency-Key` as `idempotency_key`; `202`, or a problem
/// carrying the new plan (`plan_changed`, 409) or the findings (`plan_blocked`, 422).
async fn create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    if let Some(key) = headers.get("idempotency-key") {
        let key = key
            .to_str()
            .map_err(|_| Problem::from(errors::invalid("Idempotency-Key is visible ASCII")))?;
        match body.get("idempotency_key").and_then(Value::as_str) {
            Some(given) if given != key => {
                return Err(Problem::from(errors::invalid(
                    "Idempotency-Key and idempotency_key differ",
                )));
            }
            _ => body["idempotency_key"] = json!(key),
        }
    }
    let action = h
        .actions
        .get("deploy-flow.create")
        .ok_or_else(|| Problem::from(OneError::not_found("action `deploy-flow.create`")))?;
    let access = Access::require(&h.deps.pool, &h.deps.tenancy, &p, action.permission()).await?;
    ever_one_plugin_api::schema::validate(&action.input_schema(), &body)
        .map_err(|why| Problem::from(errors::invalid(&why)))?;
    let cx = ActionContext {
        principal: access.principal,
        workspace: access.workspace,
    };
    match crate::create::create(&h.deps, &cx, body).await {
        Ok(out) => Ok((StatusCode::ACCEPTED, Json(out))),
        Err(Refusal::PlanChanged(plan)) => {
            Err(Problem::from(Refusal::PlanChanged(plan.clone()).into_error()).with("plan", plan))
        }
        Err(Refusal::Blocked(plan)) => {
            let findings = plan["findings"].clone();
            Err(Problem::from(Refusal::Blocked(plan.clone()).into_error())
                .with("findings", findings)
                .with("plan", plan))
        }
        // The caller's own flow the key answers, and whether
        // it answers this same request, the only case a client follows it as this one's.
        Err(Refusal::KeyUsed(answered)) => Err(Problem::from(
            Refusal::KeyUsed(answered.clone()).into_error(),
        )
        .with("flow", answered["flow"].clone())
        .with("flow_status", answered["status"].clone())
        .with("poll", answered["poll"].clone())
        .with("same_request", answered["same_request"].clone())),
        Err(Refusal::Error(e)) => Err(Problem::from(e)),
    }
}

async fn flows(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.list", query_input(q))
        .await
        .map(Json)
}

async fn flow(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.get", json!({ "flow": id }))
        .await
        .map(Json)
}

async fn targets(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.targets", json!({ "flow": id }))
        .await
        .map(Json)
}

async fn search(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.search_public", query_input(q))
        .await
        .map(Json)
}

async fn search_hosts(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> Answer<Json<Value>> {
    h.run(&p, "deploy-flow.search_hosts", json!({}))
        .await
        .map(Json)
}

/// The routes, relative to `/v1/deploy-flow`, with the action each one runs.
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("post", "/detect", "deploy-flow.detect"),
    ("post", "/plans", "deploy-flow.plan"),
    ("post", "/flows", "deploy-flow.create"),
    ("get", "/flows", "deploy-flow.list"),
    ("get", "/flows/{flow}", "deploy-flow.get"),
    ("get", "/flows/{flow}/targets", "deploy-flow.targets"),
    ("get", "/search", "deploy-flow.search_public"),
    ("get", "/search/hosts", "deploy-flow.search_hosts"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/detect", post(detect))
        .route("/plans", post(plan))
        .route("/flows", get(flows).post(create))
        .route("/flows/{flow}", get(flow))
        .route("/flows/{flow}/targets", get(targets))
        .route("/search", get(search))
        .route("/search/hosts", get(search_hosts))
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
        let mut params = Vec::new();
        if path.contains("{flow}") {
            params.push(json!({ "name": "flow", "in": "path", "required": true,
                                "schema": { "type": "string" } }));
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
            "operationId": name,
            "tags": ["deploy-flow"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Detected: the flow's record was made." },
                "202": { "description": "Created: the flow is applying; follow it at `poll`." },
                "422": { "description": "A pre-flight blocker stops the create (`plan_blocked`); nothing was made." },
                "400": { "description": "Invalid input (`invalid_input`), or an address no Git host here recognises." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "The flow is past this step (`flow_state`), the plan changed (`plan_changed`, with the new plan) or the idempotency key was used for another request (`idempotency_mismatch`, with your flow it answers: `flow`, `flow_status`, `poll`, and `same_request`: whether that flow answers this same request, its repository read through the same connection, ref, root, port, connection, target and choices; a create that names no flow, or detects again without naming its connection, is never the same request)." },
                "429": { "description": "Too many detections or searches this minute (retryable)." },
                "501": { "description": "The Git host cannot do this (`host_unsupported`)." },
                "503": { "description": "The Git host did not answer or limited anonymous reads (`host_unavailable`, retryable)." }
            }
        });
        if *method == "post" {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/deploy-flow{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "deploy-flow", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
