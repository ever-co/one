//! The REST surface under `/v1/discovery` (spec 080 §5). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check; refusals are
//! problem documents with a `reason` and whether asking again may work (`retryable`).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::CurrentPrincipal;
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

/// A query string as an action's input: numbers and booleans as JSON, the rest as text (a value
/// of the wrong shape stays text, and the schema refuses it).
fn query_input(query: BTreeMap<String, String>) -> Value {
    let mut input = Map::new();
    for (key, value) in query {
        let typed = match key.as_str() {
            "limit" => value
                .parse::<i64>()
                .map_or(Value::String(value), Value::from),
            "adopted" | "gone" | "active" => match value.as_str() {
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

async fn sources(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.sources", json!({})).await.map(Json)
}

async fn scan(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "discovery.scan", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn scans(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.scans.list", query_input(q))
        .await
        .map(Json)
}

async fn scan_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.scans.get", json!({ "scan": id }))
        .await
        .map(Json)
}

async fn items(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.items.list", query_input(q))
        .await
        .map(Json)
}

async fn item_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.items.get", json!({ "item": id }))
        .await
        .map(Json)
}

async fn plan(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.plan", body).await.map(Json)
}

async fn adopt(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "discovery.adopt", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn adoptions(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.adoptions.list", query_input(q))
        .await
        .map(Json)
}

async fn release(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "discovery.release", json!({ "adoption": id }))
        .await
        .map(Json)
}

/// `POST /adoptions/{adoption}/actions` `{ verb, args?, request? }`: the adoption comes from the
/// path, the act's name from `request` or the `Idempotency-Key` header. A change runs
/// `discovery.act` (`discovery:operate`); `status` and `logs` run `discovery.inspect`
/// (`discovery:read`), as `POST /adoptions/{adoption}/inspect` does.
async fn act(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(Problem::from(errors::invalid("the body is an object")));
    };
    input.insert("adoption".into(), Value::String(id));
    let reads = input
        .get("verb")
        .and_then(Value::as_str)
        .and_then(ever_one_discovery_api::Verb::parse)
        .is_some_and(ever_one_discovery_api::Verb::read_only);
    if reads {
        return h
            .run(&p, "discovery.inspect", Value::Object(input))
            .await
            .map(Json);
    }
    if !input.contains_key("request")
        && let Some(key) = headers.get("idempotency-key")
    {
        let key = key
            .to_str()
            .map_err(|_| Problem::from(errors::invalid("Idempotency-Key is printable text")))?;
        input.insert("request".into(), Value::String(key.to_owned()));
    }
    h.run(&p, "discovery.act", Value::Object(input))
        .await
        .map(Json)
}

/// `POST /adoptions/{adoption}/inspect` `{ verb, args? }`: `status` or `logs`.
async fn inspect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(Problem::from(errors::invalid("the body is an object")));
    };
    input.insert("adoption".into(), Value::String(id));
    h.run(&p, "discovery.inspect", Value::Object(input))
        .await
        .map(Json)
}

/// The routes, relative to `/v1/discovery`, with the action each one runs (the `OpenAPI`
/// fragment and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/sources", "discovery.sources"),
    ("post", "/scans", "discovery.scan"),
    ("get", "/scans", "discovery.scans.list"),
    ("get", "/scans/{scan}", "discovery.scans.get"),
    ("get", "/items", "discovery.items.list"),
    ("get", "/items/{item}", "discovery.items.get"),
    ("post", "/plans", "discovery.plan"),
    ("post", "/adoptions", "discovery.adopt"),
    ("get", "/adoptions", "discovery.adoptions.list"),
    ("delete", "/adoptions/{adoption}", "discovery.release"),
    ("post", "/adoptions/{adoption}/actions", "discovery.act"),
    ("post", "/adoptions/{adoption}/inspect", "discovery.inspect"),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/sources", get(sources))
        .route("/scans", post(scan).get(scans))
        .route("/scans/{scan}", get(scan_get))
        .route("/items", get(items))
        .route("/items/{item}", get(item_get))
        .route("/plans", post(plan))
        .route("/adoptions", post(adopt).get(adoptions))
        .route("/adoptions/{adoption}", delete(release))
        .route("/adoptions/{adoption}/actions", post(act))
        .route("/adoptions/{adoption}/inspect", post(inspect))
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
        for segment in ["scan", "item", "adoption"] {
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
            "operationId": name,
            "tags": ["discovery"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Scanned, or adopted." },
                "400": { "description": "Invalid input (problem+json, reason `invalid_input`)." },
                "403": { "description": "Missing permission (a verb that changes what runs needs `discovery:operate`)." },
                "404": { "description": "Not found, or not in your workspace (an adoption must be active)." },
                "409": { "description": "A scan of the place runs, the source refused, an item cannot be adopted (`adoption_refused`), the plan changed, or the adoption was released already." },
                "413": { "description": "The place reported more items than an inventory carries (`inventory_too_large`)." },
                "422": { "description": "The place's answer is not valid, the verb is not among the adoption's (`verb_unavailable`), or the place will not act on this adopted object (`aliases_refused`, with its reason; the rest of its alias map stays in force)." },
                "429": { "description": "One on-demand scan per place every 10 seconds (`scan_rate_limited`, retryable)." },
                "501": { "description": "The place does not carry this out now (`source_unsupported`: refused before it is sent, saying what would allow it: its owner's setting, an agent that cannot do it there, or an agent too old to say)." },
                "503": { "description": "The place cannot be reached now (`source_offline`, retryable)." },
                "504": { "description": "A change was sent and not confirmed in time (`act_unconfirmed`, not retryable: check the status first)." }
            }
        });
        if *method == "post" {
            // What the path carries is not asked for again in the body.
            let mut body = schema;
            for segment in ["scan", "item", "adoption"] {
                if path.contains(&format!("{{{segment}}}")) {
                    if let Some(props) = body.get_mut("properties").and_then(Value::as_object_mut) {
                        props.remove(segment);
                    }
                    if let Some(required) = body.get_mut("required").and_then(Value::as_array_mut) {
                        required.retain(|r| r != segment);
                    }
                }
            }
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": body } }
            });
        }
        let entry = paths
            .entry(format!("/v1/discovery{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "discovery", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_query_string_becomes_typed_input() {
        let q = [
            ("limit", "20"),
            ("gone", "true"),
            ("adopted", "false"),
            ("active", "true"),
            ("kind", "unit"),
            ("cursor", "dsi_x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(
            super::query_input(q),
            json!({ "limit": 20, "gone": true, "adopted": false, "active": true, "kind": "unit", "cursor": "dsi_x" })
        );
        // A malformed value stays text, for the schema to refuse.
        let bad = [("limit", "lots")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(super::query_input(bad), json!({ "limit": "lots" }));
    }
}
