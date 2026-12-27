//! The REST surface under `/v1/jobs` (spec 040 decision 28). Each route is one action of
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

/// `(method, path under /v1/jobs, action)` of every route.
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("post", "/resources/{resource}/run", "jobs.run"),
    ("get", "/runs", "jobs.runs.list"),
    ("get", "/runs/{run}", "jobs.runs.get"),
    ("post", "/runs/{run}/cancel", "jobs.cancel"),
    ("post", "/{job}/suspend", "jobs.suspend"),
    ("post", "/{job}/resume", "jobs.resume"),
    ("get", "", "jobs.list"),
    ("get", "/{job}", "jobs.get"),
    ("post", "/{job}/trigger", "jobs.trigger"),
    ("get", "/{job}/runs", "jobs.runs.list"),
    ("get", "/servers/{server}/tasks", "jobs.server_tasks.list"),
    (
        "post",
        "/servers/{server}/tasks/{task}",
        "jobs.server_tasks.update",
    ),
    (
        "post",
        "/servers/{server}/tasks/{task}/trigger",
        "jobs.server_tasks.trigger",
    ),
    (
        "post",
        "/servers/{server}/host-tasks",
        "jobs.host_tasks.flag",
    ),
    (
        "post",
        "/servers/{server}/tasks",
        "jobs.server_tasks.create",
    ),
    (
        "delete",
        "/servers/{server}/tasks/{task}",
        "jobs.server_tasks.delete",
    ),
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

async fn run_command(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(resource): Path<String>,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::from(OneError::invalid("the body is an object")));
    };
    input.insert("resource".into(), Value::String(resource));
    let out = h.run(&p, "jobs.run", Value::Object(input)).await?;
    let status = if out["replayed"] == true {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(out)))
}

/// The query's `keys` (and `limit`, a number) as an action's input.
fn query_input(
    q: &BTreeMap<String, String>,
    keys: &[&str],
) -> Result<Map<String, Value>, ApiError> {
    let mut input = Map::new();
    for key in keys {
        if let Some(v) = q.get(*key) {
            input.insert((*key).into(), Value::String(v.clone()));
        }
    }
    if let Some(limit) = q.get("limit") {
        let n: i64 = limit
            .parse()
            .map_err(|_| ApiError::from(OneError::invalid("limit is a number")))?;
        input.insert("limit".into(), json!(n));
    }
    Ok(input)
}

async fn list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let input = query_input(&q, &["resource", "job", "before"])?;
    h.run(&p, "jobs.runs.list", Value::Object(input))
        .await
        .map(Json)
}

async fn job_runs(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(job): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let mut input = query_input(&q, &["before"])?;
    input.insert("job".into(), Value::String(job));
    h.run(&p, "jobs.runs.list", Value::Object(input))
        .await
        .map(Json)
}

async fn jobs(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let input = query_input(&q, &["resource", "state", "before"])?;
    h.run(&p, "jobs.list", Value::Object(input)).await.map(Json)
}

async fn job(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(job): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.get", json!({ "job": job })).await.map(Json)
}

async fn trigger(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(job): Path<String>,
    body: Option<Json<Value>>,
) -> Answer<(StatusCode, Json<Value>)> {
    let mut input = match body.map(|Json(b)| b) {
        Some(Value::Object(m)) => m,
        None | Some(Value::Null) => Map::new(),
        Some(_) => return Err(ApiError::from(OneError::invalid("the body is an object"))),
    };
    input.insert("job".into(), Value::String(job));
    let out = h.run(&p, "jobs.trigger", Value::Object(input)).await?;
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
    Path(run): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.runs.get", json!({ "run": run }))
        .await
        .map(Json)
}

async fn cancel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(run): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.cancel", json!({ "run": run }))
        .await
        .map(Json)
}

async fn suspend(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(job): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.suspend", json!({ "job": job }))
        .await
        .map(Json)
}

async fn resume(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(job): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.resume", json!({ "job": job }))
        .await
        .map(Json)
}

async fn server_tasks_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.server_tasks.list", json!({ "server": server }))
        .await
        .map(Json)
}

async fn server_task_update(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((server, task)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::from(OneError::invalid("the body is an object")));
    };
    input.insert("server".into(), Value::String(server));
    input.insert("task".into(), Value::String(task));
    h.run(&p, "jobs.server_tasks.update", Value::Object(input))
        .await
        .map(Json)
}

async fn server_task_trigger(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((server, task)): Path<(String, String)>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h
        .run(
            &p,
            "jobs.server_tasks.trigger",
            json!({ "server": server, "task": task }),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

/// The body as an object, with `server` from the path.
fn with_server(body: Value, server: String) -> Result<Value, ApiError> {
    let Value::Object(mut input) = body else {
        return Err(ApiError::from(OneError::invalid("the body is an object")));
    };
    input.insert("server".into(), Value::String(server));
    Ok(Value::Object(input))
}

async fn host_tasks_flag(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "jobs.host_tasks.flag", with_server(body, server)?)
        .await
        .map(Json)
}

async fn server_task_create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "jobs.server_tasks.create", with_server(body, server)?)
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn server_task_delete(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((server, task)): Path<(String, String)>,
) -> Answer<Json<Value>> {
    h.run(
        &p,
        "jobs.server_tasks.delete",
        json!({ "server": server, "task": task }),
    )
    .await
    .map(Json)
}

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/resources/{resource}/run", post(run_command))
        .route("/runs", get(list))
        .route("/runs/{run}", get(show))
        .route("/runs/{run}/cancel", post(cancel))
        .route("/{job}/suspend", post(suspend))
        .route("/{job}/resume", post(resume))
        .route("/", get(jobs))
        .route("/{job}", get(job))
        .route("/{job}/trigger", post(trigger))
        .route("/{job}/runs", get(job_runs))
        .route(
            "/servers/{server}/tasks",
            get(server_tasks_list).post(server_task_create),
        )
        .route(
            "/servers/{server}/tasks/{task}",
            post(server_task_update).delete(server_task_delete),
        )
        .route("/servers/{server}/host-tasks", post(host_tasks_flag))
        .route(
            "/servers/{server}/tasks/{task}/trigger",
            post(server_task_trigger),
        )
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
        for field in ["resource", "run", "job", "server", "task"] {
            if path.contains(&format!("{{{field}}}")) {
                params.push(json!({ "name": field, "in": "path", "required": true, "schema": { "type": "string" } }));
                if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                    props.remove(field);
                }
                if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                    required.retain(|r| r != field);
                }
            }
        }
        let queries: &[(&str, &str)] = match (*name, path.contains("{job}")) {
            ("jobs.runs.list", false) => &[
                ("resource", "string"),
                ("job", "string"),
                ("before", "string"),
                ("limit", "integer"),
            ],
            ("jobs.runs.list", true) => &[("before", "string"), ("limit", "integer")],
            ("jobs.list", _) => &[
                ("resource", "string"),
                ("state", "string"),
                ("before", "string"),
                ("limit", "integer"),
            ],
            _ => &[],
        };
        for (q, kind) in queries {
            params.push(
                json!({ "name": q, "in": "query", "required": false, "schema": { "type": kind } }),
            );
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["jobs"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done (a start with a key seen before answers its run)." },
                "201": { "description": "Started." },
                "400": { "description": "Invalid input, or a resource that cannot run a command." },
                "403": { "description": "Missing permission." },
                "404": { "description": "Not found, or not in your workspace." }
            }
        });
        if matches!(
            *name,
            "jobs.run"
                | "jobs.trigger"
                | "jobs.server_tasks.update"
                | "jobs.server_tasks.create"
                | "jobs.host_tasks.flag"
        ) {
            operation["requestBody"] = json!({ "required": true, "content": { "application/json": { "schema": schema } } });
        }
        let entry = paths
            .entry(format!("/v1/jobs{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "jobs", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
