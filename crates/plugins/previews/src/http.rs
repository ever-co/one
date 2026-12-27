//! The REST surface under `/v1/previews` (decision 24). Each route is one action of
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
    if let Some(project) = q.get("project") {
        input.insert("project".into(), Value::String(project.clone()));
    }
    if let Some(destroyed) = q.get("destroyed") {
        input.insert(
            "destroyed".into(),
            Value::Bool(destroyed == "true" || destroyed == "1"),
        );
    }
    h.run(&p, "previews.list", Value::Object(input))
        .await
        .map(Json)
}

async fn create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "previews.create", body).await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

async fn show(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "previews.get", json!({ "preview": id }))
        .await
        .map(Json)
}

async fn destroy(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "previews.destroy", json!({ "preview": id }))
        .await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

async fn approve(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let head_sha = body.get("head_sha").cloned().unwrap_or(Value::Null);
    h.run(
        &p,
        "previews.approve",
        json!({ "preview": id, "head_sha": head_sha }),
    )
    .await
    .map(Json)
}

async fn extend(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "previews.extend", json!({ "preview": id }))
        .await
        .map(Json)
}

async fn wake(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "previews.wake", json!({ "preview": id })).await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

async fn settings_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let project = q.get("project").cloned().unwrap_or_default();
    h.run(&p, "previews.settings_get", json!({ "project": project }))
        .await
        .map(Json)
}

async fn settings_set(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<BTreeMap<String, String>>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    let project = q.get("project").cloned().unwrap_or_default();
    h.run(
        &p,
        "previews.settings_set",
        json!({ "project": project, "settings": body }),
    )
    .await
    .map(Json)
}

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/", get(list).post(create))
        .route("/settings", get(settings_get).put(settings_set))
        .route("/{preview}", get(show))
        .route("/{preview}/destroy", post(destroy))
        .route("/{preview}/approve", post(approve))
        .route("/{preview}/extend", post(extend))
        .route("/{preview}/wake", post(wake))
        .with_state(h)
}
