//! The REST surface under `/v1/accounts` (spec 081 decision 10). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check; refusals are problem
//! documents with a `reason` and whether asking again may work (`retryable`).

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
use crate::errors::{self, Problem};
use crate::imports::{self, Refusal};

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

/// A query string as an action's input: numbers and booleans as JSON, the rest as text.
fn query_input(query: BTreeMap<String, String>) -> Value {
    let mut input = Map::new();
    for (key, value) in query {
        let typed = match key.as_str() {
            "limit" => value
                .parse::<i64>()
                .map_or(Value::String(value), Value::from),
            "all" => match value.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => Value::String(value),
            },
            _ => Value::String(value),
        };
        input.insert(key, typed);
    }
    Value::Object(input)
}

async fn providers(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.providers", json!({})).await.map(Json)
}

// Never expose a malformed payload in a JSON extractor diagnostic. Inventory
// is returned solely to this request, including on an authenticated shared proxy.
async fn preview(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> impl axum::response::IntoResponse {
    let response = match body {
        Ok(Json(input)) => h.run(&p, "accounts.preview", input).await.map(Json),
        Err(_) => Err(Problem::from(errors::invalid(
            "invalid inventory preview request",
        ))),
    };
    ([(axum::http::header::CACHE_CONTROL, "no-store")], response)
}

async fn connect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "accounts.connect", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.list", query_input(q)).await.map(Json)
}

async fn get_one(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.get", json!({ "connection": id }))
        .await
        .map(Json)
}

async fn verify(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.verify", json!({ "connection": id }))
        .await
        .map(Json)
}

async fn scan(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "accounts.scan", json!({ "connection": id }))
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn disconnect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.disconnect", json!({ "connection": id }))
        .await
        .map(Json)
}

async fn adopt(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "accounts.adopt_server", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn adoptions(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.adoptions.list", query_input(q))
        .await
        .map(Json)
}

async fn adoption(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.adoptions.get", json!({ "adoption": id }))
        .await
        .map(Json)
}

async fn import_plan(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "accounts.imports.plan", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn imports_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.imports.list", query_input(q))
        .await
        .map(Json)
}

async fn import_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "accounts.imports.get", json!({ "import": id }))
        .await
        .map(Json)
}

/// `POST /imports/{import}/apply`: the `Idempotency-Key` header is the input's `idempotency_key`;
/// a refusal for a changed plan carries the new plan (`plan`), one for a blocker its `findings`.
async fn import_apply(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    if !body.is_object() {
        return Err(Problem::from(errors::invalid("the body is a JSON object")));
    }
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
    match body.get("import").and_then(Value::as_str) {
        Some(given) if given != id => {
            return Err(Problem::from(errors::invalid(
                "the path and the body name different imports",
            )));
        }
        _ => body["import"] = json!(id),
    }
    let action = h
        .actions
        .get("accounts.imports.apply")
        .ok_or_else(|| Problem::from(OneError::not_found("action `accounts.imports.apply`")))?;
    let access = Access::require(&h.deps.pool, &h.deps.tenancy, &p, action.permission()).await?;
    ever_one_plugin_api::schema::validate(&action.input_schema(), &body)
        .map_err(|why| Problem::from(errors::invalid(&why)))?;
    let input: imports::ApplyInput = serde_json::from_value(body)
        .map_err(|_| Problem::from(errors::invalid("the input is not an import apply request")))?;
    let cx = ActionContext {
        principal: access.principal,
        workspace: access.workspace,
    };
    match imports::apply(&h.deps, &cx, input).await {
        Ok(out) => Ok((StatusCode::ACCEPTED, Json(out))),
        Err(Refusal::PlanChanged(plan)) => {
            Err(Problem::from(Refusal::PlanChanged(plan.clone()).into_error()).with("plan", plan))
        }
        Err(Refusal::Blocked(blocked)) => {
            let findings = blocked["findings"].clone();
            Err(Problem::from(Refusal::Blocked(blocked).into_error()).with("findings", findings))
        }
        Err(Refusal::Error(e)) => Err(Problem::from(e)),
    }
}

/// The routes, relative to `/v1/accounts`, with the action each one runs (the `OpenAPI` fragment
/// and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/providers", "accounts.providers"),
    ("post", "/preview", "accounts.preview"),
    ("post", "/", "accounts.connect"),
    ("get", "/", "accounts.list"),
    ("get", "/{connection}", "accounts.get"),
    ("post", "/{connection}/verify", "accounts.verify"),
    ("post", "/{connection}/scan", "accounts.scan"),
    ("delete", "/{connection}", "accounts.disconnect"),
    ("post", "/adoptions", "accounts.adopt_server"),
    ("get", "/adoptions", "accounts.adoptions.list"),
    ("get", "/adoptions/{adoption}", "accounts.adoptions.get"),
    ("post", "/imports", "accounts.imports.plan"),
    ("get", "/imports", "accounts.imports.list"),
    ("get", "/imports/{import}", "accounts.imports.get"),
    ("post", "/imports/{import}/apply", "accounts.imports.apply"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/providers", get(providers))
        .route(
            "/preview",
            post(preview).layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route("/", post(connect).get(list))
        .route("/{connection}", get(get_one).delete(disconnect))
        .route("/{connection}/verify", post(verify))
        .route("/{connection}/scan", post(scan))
        .route("/adoptions", post(adopt).get(adoptions))
        .route("/adoptions/{adoption}", get(adoption))
        .route("/imports", post(import_plan).get(imports_list))
        .route("/imports/{import}", get(import_get))
        .route("/imports/{import}/apply", post(import_apply))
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
        for segment in path.split('/') {
            if let Some(param) = segment
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
            {
                params.push(json!({ "name": param, "in": "path", "required": true,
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
            "operationId": name,
            "tags": ["accounts"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Connected, scanned, adopted, or an import planned." },
                "202": { "description": "An import applied: its deploy flow runs (`flow`, `flow_poll`)." },
                "400": { "description": "Invalid input (problem+json, reason `invalid_input`)." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Connected already (`already_connected`), disconnected (`disconnected`), the credential revoked (`revoked`), or the server adopted already (`already_adopted`, naming the adoption and, while it waits for its agent, how to finish it); an import's plan changed (`plan_changed`, the new plan in `plan`), its idempotency key used for another request (`idempotency_mismatch`), or the import not `planned` (`import_state`)." },
                "422": { "description": "The credential was refused (`credential_refused`), is malformed (`credential_invalid`), or reads nothing (`nothing_readable`); or what was named is not a server a connected account holds, or has no address for `method: ssh` (`not_adoptable`); no importer reads the source (`no_importer`), the source cannot be imported that way (`not_importable`), or a blocker stands (`plan_blocked`, the blockers in `findings`)." },
                "429": { "description": "At most 10 connects a minute per workspace (`connect_rate_limited`), or a scan within discovery's window." },
                "503": { "description": "The provider or the secrets backend cannot answer now (`provider_unavailable`, `backend_failed`, retryable); or this installation has no Git deploy flow to apply an import (`deploy_flow_unavailable`)." }
            }
        });
        // A body: a post whose input has more than its path's parameters.
        let body_props = schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|props| {
                props
                    .keys()
                    .any(|prop| !path.contains(&format!("{{{prop}}}")))
            });
        if *method == "post" && body_props {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let full = if *path == "/" {
            "/v1/accounts".to_owned()
        } else {
            format!("/v1/accounts{path}")
        };
        let entry = paths
            .entry(full)
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "accounts", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
